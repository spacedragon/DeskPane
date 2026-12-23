//! When to ask a paired Host for a still picture, and whether an earlier one
//! may be shown. The Host sends one each time it comes online. Any other
//! request only brings its word that this device is still paired. Without that
//! word, or while nobody can tell, no picture of its desktop is shown.
use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};

/// The first pause after a failure is longer than the Host's own limit.
const RETRY: Duration = Duration::from_secs(15);
const REPEAT: Duration = Duration::from_secs(60);
/// How long an answer counts. The next one may take a moment and the request
/// for it up to 25 seconds.
const VALID: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Taken,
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
struct Period {
    state: State,
    /// False while this computer cannot tell. Nothing is asked meanwhile.
    certain: bool,
    /// When the Host last accepted this device. Wall time, since it also
    /// passes while this computer sleeps.
    confirmed: Option<SystemTime>,
}

/// The Hosts that are online, each with the state of its picture.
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

    /// This computer could not ask. That says nothing about the Host, so its
    /// online period and the pause after a failure go on.
    pub fn uncertain(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.certain = false;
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
            confirmed: None,
        };
        self.hosts.insert(host_id.to_owned(), period);
    }

    /// Voids every request and starts over with the Hosts that are online.
    pub fn restart(&mut self, now: Instant) {
        for period in self.hosts.values_mut() {
            period.state = State::Wanted { at: now, failed: false };
        }
    }

    /// A session left a newer picture than any request under way could bring.
    pub fn satisfied(&mut self, host_id: &str, now: Instant) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.state = State::Wanted { at: now + REPEAT, failed: false };
        }
    }

    /// The Host has just accepted this device, here or in a session.
    pub fn confirm(&mut self, host_id: &str, time: SystemTime) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.confirmed = Some(time);
        }
    }

    /// The Host grants nothing at the moment, but may later.
    pub fn deny(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.confirmed = None;
        }
    }

    /// The pairing has ended. Nothing is asked until it is paired again or was
    /// offline.
    pub fn revoke(&mut self, host_id: &str) {
        self.deny(host_id);
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.state = State::Done;
        }
    }

    /// Whether a picture of this Host's desktop may be shown.
    pub fn permitted(&self, host_id: &str, time: SystemTime) -> bool {
        self.hosts.get(host_id).is_some_and(|period| {
            // A clock that went backwards confirms nothing.
            let age = period.confirmed.and_then(|at| time.duration_since(at).ok());
            period.certain && age.is_some_and(|age| age < VALID)
        })
    }

    pub fn due(&self, now: Instant) -> Vec<String> {
        self.hosts
            .iter()
            .filter(|(_, p)| p.certain && matches!(p.state, State::Wanted { at, .. } if at <= now))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Returns the number that the answer has to name.
    pub fn ask(&mut self, host_id: &str) -> Option<u64> {
        let state = &mut self.hosts.get_mut(host_id)?.state;
        let State::Wanted { failed, .. } = *state else {
            return None;
        };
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
            Outcome::Taken => State::Wanted { at: now + REPEAT, failed: false },
            Outcome::Failed => State::Wanted {
                at: now + if failed { REPEAT } else { RETRY },
                failed: true,
            },
            Outcome::Unsupported => State::Done,
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_asked_when_it_comes_online_and_then_once_a_minute() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        assert!(s.due(now).is_empty());
        s.online("a", now);
        assert_eq!(s.due(now), ["a"]);
        let request = s.ask("a").unwrap();
        // Checks and redraws go on meanwhile and afterwards.
        s.online("a", now);
        assert!(s.due(now).is_empty() && s.ask("a").is_none());
        assert!(s.answered("a", request, Outcome::Taken, now));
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
            s.ask("a").unwrap()
        };
        let interrupt: [fn(&mut OnlineSnapshots, Instant); 6] = [
            |s, _| s.offline("a"),
            |s, now| {
                s.offline("a");
                s.online("a", now);
                s.ask("a").unwrap();
            },
            |s, now| s.renew("a", now),
            |s, now| s.restart(now),
            |s, now| s.satisfied("a", now),
            |s, _| s.revoke("a"),
        ];
        for change in interrupt {
            s.offline("a");
            let request = ask(&mut s);
            change(&mut s, now);
            assert!(!s.answered("a", request, Outcome::Taken, now));
        }
        // Another Host's answer never counts for this one.
        s.offline("a");
        let request = ask(&mut s);
        s.online("b", now);
        assert!(!s.answered("b", request, Outcome::Taken, now));
        assert!(s.answered("a", request, Outcome::Taken, now));
    }

    #[test]
    fn failures_are_repeated_slowly_and_unsupported_hosts_are_left_alone() {
        let (mut s, mut now) = (OnlineSnapshots::default(), Instant::now());
        s.online("a", now);
        for pause in [15, 60, 60] {
            let request = s.ask("a").unwrap();
            assert!(s.answered("a", request, Outcome::Failed, now));
            assert!(s.due(now + Duration::from_secs(pause - 1)).is_empty());
            now += Duration::from_secs(pause);
            assert_eq!(s.due(now), ["a"]);
        }
        let request = s.ask("a").unwrap();
        assert!(s.answered("a", request, Outcome::Unsupported, now));
        assert!(s.due(now + Duration::from_secs(86_400)).is_empty());
    }

    #[test]
    fn not_knowing_neither_ends_the_period_nor_the_pause() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        s.online("a", now);
        let request = s.ask("a").unwrap();
        assert!(s.answered("a", request, Outcome::Failed, now));
        s.uncertain("a");
        s.online("a", now);
        assert!(s.due(now + RETRY / 2).is_empty(), "still pausing");
        s.uncertain("a");
        assert!(s.due(now + RETRY).is_empty(), "nobody to ask");
        s.online("a", now + RETRY);
        assert_eq!(s.due(now + RETRY), ["a"]);

        let request = s.ask("a").unwrap();
        s.uncertain("a");
        assert!(s.answered("a", request, Outcome::Taken, now));
        s.online("a", now);
        assert!(s.due(now).is_empty());
        // Unknown before it was ever online starts nothing.
        s.uncertain("b");
        assert!(s.due(now).is_empty());
    }

    #[test]
    fn a_picture_from_a_session_counts_only_while_online() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        s.satisfied("a", now);
        s.online("a", now);
        assert_eq!(s.due(now), ["a"]);
        s.satisfied("a", now);
        assert!(s.due(now).is_empty());
    }

    #[test]
    fn a_picture_is_shown_only_while_the_host_confirms_this_device() {
        let (mut s, now, time) = (OnlineSnapshots::default(), Instant::now(), SystemTime::now());
        let accepted = |s: &mut OnlineSnapshots| {
            s.online("a", now);
            s.confirm("a", time);
            assert!(s.permitted("a", time) && s.permitted("a", time + VALID / 2));
        };
        s.confirm("a", time);
        assert!(!s.permitted("a", time), "never seen online");
        s.online("a", now);
        assert!(!s.permitted("a", time), "reachable, but nothing about the pairing");
        accepted(&mut s);
        assert!(!s.permitted("b", time));
        assert!(!s.permitted("a", time + VALID), "too long ago");
        assert!(!s.permitted("a", time - Duration::from_secs(1)), "the clock was set back");
        s.uncertain("a");
        assert!(!s.permitted("a", time), "this computer cannot tell");
        let end: [fn(&mut OnlineSnapshots, Instant); 4] = [
            |s, _| s.deny("a"),
            |s, _| s.revoke("a"),
            |s, now| s.renew("a", now),
            |s, now| {
                s.offline("a");
                s.online("a", now);
            },
        ];
        for end in end {
            accepted(&mut s);
            end(&mut s, now);
            assert!(!s.permitted("a", time));
        }
        s.revoke("a");
        assert!(s.due(now + REPEAT).is_empty(), "asking again is pointless");
    }

    #[test]
    fn a_confirmation_lasts_until_the_next_answer_is_due() {
        // The clock of the window looks every three seconds.
        let next = REPEAT + Duration::from_secs(3) + crate::transport::snapshot::TIMEOUT;
        assert!(next < VALID);
    }
}
