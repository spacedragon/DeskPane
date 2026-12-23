//! When to ask a paired Host for a frosted preview, and how long one may be
//! shown. The Host sends one each time it comes online. Any other request only
//! brings its word that this device is still paired and that its desktop is
//! neither locked nor masked. Without that word, or while nobody can tell, the
//! preview is gone for good. It is kept here and nowhere else, never in a file,
//! so that none comes back after a restart.
use deskpane_protocol::FrostedPreview;
use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};

/// The first pause after a failure is longer than the Host's own limit.
const RETRY: Duration = Duration::from_secs(15);
const REPEAT: Duration = Duration::from_secs(30);
/// Between two requests, however often a preview is in doubt.
const PAUSE: Duration = Duration::from_secs(5);
/// How long an answer counts. The next one may take a moment and the request
/// for it up to 25 seconds.
const VALID: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A preview, or the word that the last one is still valid.
    Granted,
    /// Nothing now, perhaps later.
    Failed,
    /// This Host never sends one, for example because it is too old.
    Unsupported,
}

#[derive(Debug)]
enum State {
    Wanted { at: Instant, failed: bool },
    Asked { request: u64, failed: bool },
    Done,
}

#[derive(Debug)]
struct Held {
    preview: FrostedPreview,
    taken: SystemTime,
    /// When the Host last allowed it. Wall time, since it also passes while
    /// this computer sleeps.
    confirmed: SystemTime,
    /// Not shown until the next word of the Host.
    doubted: bool,
}

#[derive(Debug)]
struct Period {
    state: State,
    /// False while this computer cannot tell. Nothing is asked meanwhile.
    certain: bool,
    asked: Option<Instant>,
    held: Option<Held>,
}

/// The Hosts that are online, each with its preview.
#[derive(Debug, Default)]
pub struct OnlineSnapshots {
    hosts: HashMap<String, Period>,
    last_request: u64,
}

impl OnlineSnapshots {
    /// Repeating this while the Host stays online changes nothing.
    pub fn online(&mut self, host_id: &str, now: Instant) {
        match self.hosts.get_mut(host_id) {
            Some(period) => period.certain = true,
            None => self.renew(host_id, now),
        }
    }

    /// This computer could not ask. Its online period and the pause after a
    /// failure go on, but nobody vouches for the preview.
    pub fn uncertain(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.certain = false;
            period.held = None;
        }
    }

    /// Went offline, or is no longer paired. A late answer is void.
    pub fn offline(&mut self, host_id: &str) {
        self.hosts.remove(host_id);
    }

    /// Asks again although the Host stayed online, after pairing it anew.
    pub fn renew(&mut self, host_id: &str, now: Instant) {
        let period = Period {
            state: State::Wanted { at: now, failed: false },
            certain: true,
            asked: None,
            held: None,
        };
        self.hosts.insert(host_id.to_owned(), period);
    }

    /// Drops every preview, voids every request and starts over with the Hosts
    /// that are online.
    pub fn restart(&mut self, now: Instant) {
        for period in self.hosts.values_mut() {
            period.state = State::Wanted { at: now, failed: false };
            period.held = None;
        }
    }

    pub fn hold(&mut self, host_id: &str, preview: FrostedPreview, time: SystemTime) {
        if let Some(period) = self.hosts.get_mut(host_id).filter(|p| p.certain) {
            period.held = Some(Held { preview, taken: time, confirmed: time, doubted: false });
        }
    }

    /// The Host has just said that the preview is still valid. One that ran out
    /// before does not come back.
    pub fn confirm(&mut self, host_id: &str, time: SystemTime) {
        self.expire(time);
        if let Some(held) = self.hosts.get_mut(host_id).and_then(|p| p.held.as_mut()) {
            held.confirmed = time;
            held.doubted = false;
        }
    }

    /// Perhaps the desktop is locked, or was during a session that has ended.
    /// The Host is asked at once and nothing is shown before it answers.
    pub fn doubt(&mut self, host_id: &str, now: Instant) {
        if let Some(period) = self.hosts.get_mut(host_id)
            && let Some(held) = &mut period.held
        {
            held.doubted = true;
            let at = period.asked.map_or(now, |asked| now.max(asked + PAUSE));
            period.state = State::Wanted { at, failed: false };
        }
    }

    /// The Host is paused, locked or masked, or does not say why it refuses.
    pub fn withdraw(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.held = None;
        }
    }

    /// The pairing has ended. Nothing is asked until it is paired again or was
    /// offline.
    pub fn revoke(&mut self, host_id: &str) {
        self.withdraw(host_id);
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.state = State::Done;
        }
    }

    /// Drops what the Hosts have not confirmed for too long. Call regularly.
    pub fn expire(&mut self, time: SystemTime) {
        for period in self.hosts.values_mut() {
            period.held.take_if(|held| !held.valid(time));
        }
    }

    pub fn holds(&self, host_id: &str) -> bool {
        self.hosts.get(host_id).is_some_and(|p| p.held.is_some())
    }

    /// What may be shown at this moment, and when it was taken.
    pub fn preview(&self, host_id: &str, time: SystemTime) -> Option<(FrostedPreview, SystemTime)> {
        let held = self.hosts.get(host_id)?.held.as_ref()?;
        (held.valid(time) && !held.doubted).then_some((held.preview, held.taken))
    }

    pub fn due(&self, now: Instant) -> Vec<String> {
        self.hosts
            .iter()
            .filter(|(_, p)| p.certain && matches!(p.state, State::Wanted { at, .. } if at <= now))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Returns the number that the answer has to name.
    pub fn ask(&mut self, host_id: &str, now: Instant) -> Option<u64> {
        let Period { state, asked, .. } = self.hosts.get_mut(host_id)?;
        let State::Wanted { failed, .. } = *state else {
            return None;
        };
        *asked = Some(now);
        self.last_request += 1;
        let request = self.last_request;
        *state = State::Asked { request, failed };
        Some(request)
    }

    /// Whether the answer still counts. Anything else must be thrown away.
    pub fn answered(&mut self, host_id: &str, request: u64, outcome: Outcome, now: Instant) -> bool {
        let Some(Period { state, .. }) = self.hosts.get_mut(host_id) else {
            return false;
        };
        let State::Asked { request: current, failed } = *state else {
            return false;
        };
        if current != request {
            return false;
        }
        *state = match outcome {
            Outcome::Granted => State::Wanted { at: now + REPEAT, failed: false },
            Outcome::Failed => State::Wanted {
                at: now + if failed { REPEAT } else { RETRY },
                failed: true,
            },
            Outcome::Unsupported => State::Done,
        };
        true
    }
}

impl Held {
    fn valid(&self, time: SystemTime) -> bool {
        // A clock that went backwards confirms nothing.
        time.duration_since(self.confirmed).is_ok_and(|age| age < VALID)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_asked_when_it_comes_online_and_then_regularly() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        assert!(s.due(now).is_empty());
        s.online("a", now);
        assert_eq!(s.due(now), ["a"]);
        let request = s.ask("a", now).unwrap();
        // Checks and redraws go on meanwhile and afterwards.
        s.online("a", now);
        assert!(s.due(now).is_empty() && s.ask("a", now).is_none());
        assert!(s.answered("a", request, Outcome::Granted, now));
        s.online("a", now);
        assert!(s.due(now + REPEAT / 2).is_empty());
        assert_eq!(s.due(now + REPEAT), ["a"]);

        s.offline("a");
        s.online("a", now);
        assert_eq!(s.due(now), ["a"]);
    }

    #[test]
    fn late_answers_are_void() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        let ask = |s: &mut OnlineSnapshots| {
            s.online("a", now);
            s.ask("a", now).unwrap()
        };
        let interrupt: [fn(&mut OnlineSnapshots, Instant); 5] = [
            |s, _| s.offline("a"),
            |s, now| {
                s.offline("a");
                s.online("a", now);
                s.ask("a", now).unwrap();
            },
            |s, now| s.renew("a", now),
            |s, now| s.restart(now),
            |s, _| s.revoke("a"),
        ];
        for change in interrupt {
            s.offline("a");
            let request = ask(&mut s);
            change(&mut s, now);
            assert!(!s.answered("a", request, Outcome::Granted, now));
        }
        // Another Host's answer never counts for this one.
        s.offline("a");
        let request = ask(&mut s);
        s.online("b", now);
        assert!(!s.answered("b", request, Outcome::Granted, now));
        assert!(s.answered("a", request, Outcome::Granted, now));
    }

    #[test]
    fn failures_are_repeated_slowly_and_unsupported_hosts_are_left_alone() {
        let (mut s, mut now) = (OnlineSnapshots::default(), Instant::now());
        s.online("a", now);
        for pause in [15, 30, 30] {
            let request = s.ask("a", now).unwrap();
            assert!(s.answered("a", request, Outcome::Failed, now));
            assert!(s.due(now + Duration::from_secs(pause - 1)).is_empty());
            now += Duration::from_secs(pause);
            assert_eq!(s.due(now), ["a"]);
        }
        let request = s.ask("a", now).unwrap();
        assert!(s.answered("a", request, Outcome::Unsupported, now));
        assert!(s.due(now + Duration::from_secs(86_400)).is_empty());
    }

    #[test]
    fn not_knowing_neither_ends_the_period_nor_the_pause() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        s.online("a", now);
        let request = s.ask("a", now).unwrap();
        assert!(s.answered("a", request, Outcome::Failed, now));
        s.uncertain("a");
        s.online("a", now);
        assert!(s.due(now + RETRY / 2).is_empty(), "still pausing");
        s.uncertain("a");
        assert!(s.due(now + RETRY).is_empty(), "nobody to ask");
        s.online("a", now + RETRY);
        assert_eq!(s.due(now + RETRY), ["a"]);

        let request = s.ask("a", now).unwrap();
        s.uncertain("a");
        assert!(s.answered("a", request, Outcome::Granted, now));
        s.online("a", now);
        assert!(s.due(now).is_empty());
        // Unknown before it was ever online starts nothing.
        s.uncertain("b");
        assert!(s.due(now).is_empty());
    }

    fn frosted(shade: u8) -> FrostedPreview {
        FrostedPreview::from_bgra(128, 80, 512, &[shade; 128 * 80 * 4]).unwrap()
    }

    #[test]
    fn a_preview_is_gone_for_good_once_the_host_does_not_vouch_for_it() {
        let (mut s, now, time) = (OnlineSnapshots::default(), Instant::now(), SystemTime::now());
        let after = |secs| time + Duration::from_secs(secs);
        s.hold("a", frosted(10), time);
        assert!(!s.holds("a"), "never seen online");
        let end: [(&str, fn(&mut OnlineSnapshots, Instant, SystemTime)); 9] = [
            ("locked, masked or paused", |s, _, _| s.withdraw("a")),
            ("revoked", |s, _, _| s.revoke("a")),
            ("offline", |s, _, _| s.offline("a")),
            ("unknown here", |s, _, _| s.uncertain("a")),
            ("paired again", |s, now, _| s.renew("a", now)),
            ("turned off", |s, now, _| s.restart(now)),
            ("no answer for too long", |s, _, time| s.expire(time + VALID)),
            ("an answer that came too late", |s, _, time| s.confirm("a", time + VALID)),
            ("the clock was set back", |s, _, time| s.expire(time - Duration::from_secs(1))),
        ];
        for (why, end) in end {
            s.offline("a");
            s.online("a", now);
            assert!(s.preview("a", time).is_none(), "reachable, but no word about it");
            s.hold("a", frosted(10), time);
            assert_eq!(s.preview("a", after(89)), Some((frosted(10), time)));
            assert!(s.preview("b", time).is_none() && s.preview("a", after(90)).is_none());
            end(&mut s, now, time);
            // Whatever happens later, only a new one is shown.
            s.online("a", now);
            s.confirm("a", time);
            assert!(!s.holds("a") && s.preview("a", time).is_none(), "{why}");
        }
        s.online("a", now);
        s.hold("a", frosted(10), time);
        s.confirm("a", after(80));
        assert_eq!(s.preview("a", after(160)), Some((frosted(10), time)), "keeps its own time");
        // An answer from before the end of a session does not count.
        s.doubt("a", now);
        assert_eq!(s.due(now), ["a"]);
        let request = s.ask("a", now).unwrap();
        s.doubt("a", now);
        assert!(s.due(now).is_empty(), "no series of requests");
        assert!(!s.answered("a", request, Outcome::Granted, now));
        assert!(s.holds("a") && s.preview("a", after(81)).is_none());
        assert_eq!(s.due(now + PAUSE), ["a"]);
        s.confirm("a", after(82));
        assert_eq!(s.preview("a", after(83)), Some((frosted(10), time)));
        s.revoke("a");
        assert!(s.due(now + REPEAT).is_empty(), "asking again is pointless");
    }

    #[test]
    fn one_missed_answer_does_not_end_a_preview() {
        // The clock looks every five seconds. The first request fails at once,
        // or the only one takes as long as it may.
        let tick = Duration::from_secs(5);
        let next = REPEAT + tick + crate::transport::snapshot::TIMEOUT;
        assert!(next < VALID);
        assert!(REPEAT + tick + RETRY + tick + crate::transport::snapshot::TIMEOUT < VALID);
    }
}
