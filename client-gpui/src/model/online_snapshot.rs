//! When to ask a paired Host for a still picture: once each time it comes
//! online, however often its state is checked or the window is drawn again.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// A failed request is repeated, more slowly each time. The Host may be locked
/// or in use for hours. The first pause is longer than its own limit.
const RETRY: [Duration; 4] = [
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(600),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Taken,
    /// Nothing now, perhaps later.
    Unavailable,
    /// This Host never sends one, for example because it is too old.
    Unsupported,
}

#[derive(Debug)]
enum State {
    Wanted { at: Instant, failures: usize },
    Asked { request: u64, failures: usize },
    Done,
}

#[derive(Debug)]
struct Period {
    state: State,
    /// False while this computer cannot tell. Nothing is asked meanwhile.
    certain: bool,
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
            state: State::Wanted { at: now, failures: 0 },
            certain: true,
        };
        self.hosts.insert(host_id.to_owned(), period);
    }

    /// Voids every request and starts over with the Hosts that are online.
    pub fn restart(&mut self, now: Instant) {
        for period in self.hosts.values_mut() {
            period.state = State::Wanted { at: now, failures: 0 };
        }
    }

    /// A session left a newer picture than any request could bring.
    pub fn satisfied(&mut self, host_id: &str) {
        if let Some(period) = self.hosts.get_mut(host_id) {
            period.state = State::Done;
        }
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
        let State::Wanted { failures, .. } = *state else {
            return None;
        };
        self.last_request += 1;
        let request = self.last_request;
        *state = State::Asked { request, failures };
        Some(request)
    }

    /// Whether the answer still counts. Anything else must be thrown away.
    pub fn answered(&mut self, host_id: &str, request: u64, outcome: Outcome, now: Instant) -> bool {
        let Some(Period { state, .. }) = self.hosts.get_mut(host_id) else {
            return false;
        };
        let State::Asked { request: current, failures } = *state else {
            return false;
        };
        if current != request {
            return false;
        }
        *state = match outcome {
            Outcome::Taken | Outcome::Unsupported => State::Done,
            Outcome::Unavailable => State::Wanted {
                at: now + RETRY[failures.min(RETRY.len() - 1)],
                failures: failures + 1,
            },
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_picture_each_time_a_host_comes_online() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        assert!(s.due(now).is_empty());
        s.online("a", now);
        assert_eq!(s.due(now), ["a"]);
        let request = s.ask("a").unwrap();
        // Checks and redraws go on meanwhile and afterwards.
        s.online("a", now);
        assert!(s.due(now).is_empty() && s.ask("a").is_none());
        assert!(s.answered("a", request, Outcome::Taken, now));
        let later = now + Duration::from_secs(86_400);
        s.online("a", later);
        assert!(s.due(later).is_empty());

        s.offline("a");
        s.online("a", later);
        assert_eq!(s.due(later), ["a"]);
    }

    #[test]
    fn late_answers_are_void() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        let ask = |s: &mut OnlineSnapshots| {
            s.online("a", now);
            s.ask("a").unwrap()
        };
        let interrupt: [fn(&mut OnlineSnapshots, Instant); 5] = [
            |s, _| s.offline("a"),
            |s, now| {
                s.offline("a");
                s.online("a", now);
                s.ask("a").unwrap();
            },
            |s, now| s.renew("a", now),
            |s, now| s.restart(now),
            |s, _| s.satisfied("a"),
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
        for pause in [15, 60, 300, 600, 600] {
            let request = s.ask("a").unwrap();
            assert!(s.answered("a", request, Outcome::Unavailable, now));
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
        assert!(s.answered("a", request, Outcome::Unavailable, now));
        s.uncertain("a");
        s.online("a", now);
        assert!(s.due(now + RETRY[0] / 2).is_empty(), "still pausing");
        s.uncertain("a");
        assert!(s.due(now + RETRY[0]).is_empty(), "nobody to ask");
        s.online("a", now + RETRY[0]);
        assert_eq!(s.due(now + RETRY[0]), ["a"]);

        let request = s.ask("a").unwrap();
        s.uncertain("a");
        assert!(s.answered("a", request, Outcome::Taken, now));
        s.online("a", now);
        assert!(s.due(now + Duration::from_secs(86_400)).is_empty());
        // Unknown before it was ever online starts nothing.
        s.uncertain("b");
        assert!(s.due(now).is_empty());
    }

    #[test]
    fn a_picture_from_a_session_counts_only_while_online() {
        let (mut s, now) = (OnlineSnapshots::default(), Instant::now());
        s.satisfied("a");
        s.online("a", now);
        assert_eq!(s.due(now), ["a"]);
        s.satisfied("a");
        assert!(s.due(now).is_empty());
    }
}
