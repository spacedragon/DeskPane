//! Single-flight background reporter. Persist snapshot before sending a change
//! and after each response. Send the returned body to PUT /v1/host. A timeout
//! or ambiguous transport failure must complete as Unavailable.
use super::{Time, MINUTE};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use deskpane_code::Number;
use iroh_base::SecretKey;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DAY: u64 = 1440 * MINUTE;
fn valid(s: &str) -> bool {
    s.len() <= 255
        && url::Url::parse(s).is_ok_and(|u| {
            u.scheme() == "https"
                && u.as_str() == s
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Accepted(Number),
    Clock(u64),
    Conflict(u64),
    Limited(u64),
    BadRequest,
    Unavailable(u64),
}
impl Reply {
    pub fn parse(status: u16, body: &[u8], retry_seconds: Option<u64>) -> Self {
        let delay = retry_seconds.unwrap_or_default().saturating_mul(1000);
        let v: Value = serde_json::from_slice(body).unwrap_or_default();
        match (status, v["error"].as_str(), v["time"].as_u64()) {
            (200, None, _) => v["number"]
                .as_str()
                .and_then(|s| Number::canonical(s).ok())
                .map(Self::Accepted)
                .unwrap_or(Self::Unavailable(delay)),
            (400, Some("clock"), Some(t)) => Self::Clock(t),
            (409, Some("conflict"), Some(t)) => Self::Conflict(t),
            (400, Some("bad_request"), _) => Self::BadRequest,
            (429, Some("limited"), _) => Self::Limited(delay),
            _ => Self::Unavailable(delay),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    number: Option<String>,
    relay: String,
    due: u64,
    recover: bool,
    day: u64,
    moves: u8,
    changes: u8,
    last_move: Option<u64>,
}
#[derive(Default)]
pub struct Reporter {
    saved: Saved,
    relay: Option<(String, u64)>,
    flight: Option<(String, bool)>,
    force: bool,
    change: bool,
    blocked: bool,
    next: u64,
    backoff: u64,
    suggestion: Option<(u64, u64)>,
}
impl Reporter {
    pub fn snapshot(&self) -> Vec<u8> {
        serde_json::to_vec(&self.saved).unwrap()
    }
    pub fn restore(data: &[u8]) -> Option<Self> {
        let saved: Saved = serde_json::from_slice(data).ok()?;
        if let Some(n) = &saved.number {
            Number::canonical(n).ok()?;
        }
        if !saved.relay.is_empty() && !valid(&saved.relay) {
            return None;
        }
        Some(Self {
            saved,
            ..Self::default()
        })
    }
    pub fn number(&self) -> Option<Number> {
        Number::canonical(self.saved.number.as_deref()?).ok()
    }
    pub fn stale(&self) -> bool {
        self.relay
            .as_ref()
            .is_none_or(|(r, _)| *r != self.saved.relay)
            || self.saved.recover
    }
    /// Connected home relay. None pauses all reports. Set reenabled only
    /// on an explicit switch from disabled to enabled, never on startup.
    pub fn observe(&mut self, now: Time, relay: Option<&str>, reenabled: bool) {
        let relay = relay.filter(|r| valid(r));
        if relay != self.relay.as_ref().map(|(r, _)| r.as_str()) {
            self.relay = relay.map(|s| (s.to_owned(), now.mono_ms));
            self.blocked = false;
        }
        self.force |= reenabled && self.number().is_some();
    }
    fn roll_day(&mut self, now: Time) {
        if now.unix_ms / DAY > self.saved.day {
            self.saved.day = now.unix_ms / DAY;
            self.saved.moves = 0;
            self.saved.changes = 0;
        }
    }
    pub fn change(&mut self, now: Time) -> bool {
        self.roll_day(now);
        if self.number().is_none()
            || self.relay.is_none()
            || self.flight.is_some()
            || self.change
            || self.saved.recover
            || self.saved.changes >= 3
            || self.blocked
        {
            return false;
        }
        self.change = true;
        true
    }
    /// Poll on a timer and on code creation. An installed, unused host
    /// without a code or saved number remains completely silent.
    pub fn poll(
        &mut self,
        now: Time,
        key: &SecretKey,
        active: bool,
        created: bool,
    ) -> Option<Vec<u8>> {
        self.roll_day(now);
        let (relay, since) = self.relay.as_ref()?;
        if self.flight.is_some() || self.blocked || now.mono_ms < self.next {
            return None;
        }
        let known = self.number().is_some();
        let due = known && now.unix_ms >= self.saved.due;
        let moved = known && relay != &self.saved.relay;
        let urgent = self.change || self.saved.recover || self.force;
        if !urgent {
            if !known && !active && !created {
                return None;
            }
            if known && !due {
                if !moved
                    || self.saved.moves >= 24
                    || self
                        .saved
                        .last_move
                        .is_some_and(|t| now.unix_ms.saturating_sub(t) < MINUTE)
                    || (!created && now.mono_ms.saturating_sub(*since) < 30_000)
                {
                    return None;
                }
                self.saved.moves += 1;
                self.saved.last_move = Some(now.unix_ms);
            }
        }
        let time = self.suggestion.map_or(now.unix_ms, |(t, base)| {
            t.saturating_add(now.mono_ms.saturating_sub(base))
        });
        let mut bytes = b"deskpane-directory-v1\0".to_vec();
        bytes.push(if self.change { 2 } else { 1 });
        bytes.extend(key.public().as_bytes());
        bytes.extend(time.to_be_bytes());
        bytes.extend((relay.len() as u16).to_be_bytes());
        bytes.extend(relay.as_bytes());
        bytes.extend(key.sign(&bytes).to_bytes());
        let mut body = serde_json::json!({"record":URL_SAFE_NO_PAD.encode(bytes)});
        if self.change {
            self.saved.recover = true;
        } else if let Some(n) = self.number() {
            body["number"] = Value::from(n.digits());
        }
        self.flight = Some((relay.clone(), self.change));
        self.force = false;
        Some(serde_json::to_vec(&body).unwrap())
    }
    /// Returns the new number only when it replaces a saved one.
    pub fn complete(&mut self, now: Time, reply: Reply) -> Option<Number> {
        let (relay, change) = self.flight.take()?;
        self.roll_day(now);
        self.next = now.mono_ms;
        match reply {
            Reply::Accepted(n) => {
                let changed = self.number().is_some_and(|old| old != n);
                if change || (self.saved.recover && changed) {
                    self.saved.changes = self.saved.changes.saturating_add(1);
                }
                self.saved.number = Some(n.digits().to_owned());
                self.saved.relay = relay;
                self.saved.due = now
                    .unix_ms
                    .saturating_add(7 * DAY + rand::thread_rng().gen_range(0..DAY));
                self.saved.recover = false;
                self.change = false;
                self.backoff = 0;
                return changed.then_some(n);
            }
            Reply::Clock(t) | Reply::Conflict(t) => {
                self.next = self.next.saturating_add(1000);
                self.suggestion = Some((t, self.next));
                self.force = true;
            }
            Reply::BadRequest => {
                self.blocked = true;
                if change {
                    self.saved.recover = false;
                    self.change = false;
                }
            }
            Reply::Limited(delay) => {
                self.next = self
                    .next
                    .saturating_add(if delay == 0 { MINUTE } else { delay });
                self.force = true;
            }
            Reply::Unavailable(delay) => {
                self.change = false;
                self.backoff = (self.backoff * 2).clamp(10_000, 10 * MINUTE);
                self.next = self.next.saturating_add(delay.max(self.backoff));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const RELAY: &str = "https://relay.example.org/";
    const OTHER: &str = "https://other.example.org/";
    fn t(ms: u64) -> Time {
        Time {
            unix_ms: ms,
            mono_ms: ms,
        }
    }
    fn key() -> SecretKey {
        SecretKey::from_bytes(&[1; 32])
    }
    fn number() -> Number {
        Number::canonical("482913053").unwrap()
    }
    fn other() -> Number {
        Number::canonical("100000006").unwrap()
    }
    fn body(data: Vec<u8>) -> Value {
        serde_json::from_slice(&data).unwrap()
    }
    fn bytes(data: Vec<u8>) -> Vec<u8> {
        URL_SAFE_NO_PAD
            .decode(body(data)["record"].as_str().unwrap())
            .unwrap()
    }
    fn signed_at(data: Vec<u8>) -> u64 {
        u64::from_be_bytes(bytes(data)[55..63].try_into().unwrap())
    }
    fn ready() -> Reporter {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        assert!(r.poll(t(0), &key(), true, true).is_some());
        r.complete(t(0), Reply::Accepted(number()));
        r
    }
    #[test]
    fn signed_put_and_change_match_published_vectors() {
        let v: Value = serde_json::from_str(include_str!(
            "../../../../protocol/test-vectors/directory-v1.json"
        ))
        .unwrap();
        let secret = v["keys"][0]["secret"].as_str().unwrap();
        let key = SecretKey::from_bytes(&std::array::from_fn(|i| {
            u8::from_str_radix(&secret[i * 2..i * 2 + 2], 16).unwrap()
        }));
        let mut r = Reporter::default();
        for index in [0, 4] {
            let record = &v["records"][index];
            let now = t(record["time_ms"].as_u64().unwrap());
            r.observe(now, Some(RELAY), false);
            if index == 4 {
                assert!(r.change(now))
            }
            let request = body(r.poll(now, &key, true, true).unwrap());
            assert!(request["record"] == record["record"]);
            assert!(r.poll(now, &key, true, true).is_none());
            r.complete(now, Reply::Accepted(number()));
        }
    }
    #[test]
    fn renewal_restore_and_address_stability() {
        let mut r = Reporter::default();
        assert!(r.poll(t(0), &key(), true, true).is_none());
        for address in [
            "http://example.org/",
            "https://example.org",
            "https://user@example.org/",
            "https://example.org/?q",
        ] {
            r.observe(t(0), Some(address), false);
            assert!(r.poll(t(0), &key(), true, true).is_none());
        }
        r.observe(t(0), Some(RELAY), false);
        assert!(r.poll(t(0), &key(), false, false).is_none());
        let r = ready();
        let due = r.saved.due;
        assert!((7 * DAY..8 * DAY).contains(&due));
        let data = r.snapshot();
        assert!(!String::from_utf8_lossy(&data).contains("record"));
        let mut r = Reporter::restore(&data).unwrap();
        r.observe(t(due - 1), Some(RELAY), false);
        assert!(r.poll(t(due - 1), &key(), true, true).is_none());
        let req = body(r.poll(t(due), &key(), false, false).unwrap());
        assert_eq!(req["number"], number().digits());
        assert_eq!(r.complete(t(due), Reply::Accepted(other())), Some(other()));
        r.observe(t(due), None, false);
        assert!(r.poll(t(due), &key(), true, true).is_none());
        r.observe(t(due), Some(RELAY), true);
        assert!(r.poll(t(due), &key(), false, false).is_some());
    }
    #[test]
    fn stable_relay_minute_and_daily_limits() {
        let mut r = ready();
        for i in 0..24 {
            let now = i * MINUTE;
            let relay = if i % 2 == 0 { OTHER } else { RELAY };
            r.observe(t(now), Some(relay), false);
            r.observe(t(now + 1), Some(relay), false);
            assert!(r.poll(t(now + 29_999), &key(), false, false).is_none());
            assert!(r.poll(t(now + 30_000), &key(), false, false).is_some());
            r.complete(t(now + 30_000), Reply::Accepted(number()));
        }
        r.observe(t(24 * MINUTE), Some(OTHER), false);
        assert!(r.poll(t(DAY - 1), &key(), false, false).is_none());
        assert!(r.poll(t(DAY), &key(), false, false).is_some());
    }
    #[test]
    fn ambiguous_change_recovers_by_put_even_after_restart() {
        let mut r = ready();
        assert!(r.change(t(0)));
        assert_eq!(bytes(r.poll(t(0), &key(), false, false).unwrap())[22], 2);
        let snapshot = r.snapshot();
        r.complete(t(0), Reply::Unavailable(0));
        assert!(!r.change(t(0)));
        assert!(r.poll(t(9999), &key(), false, false).is_none());
        assert_eq!(
            bytes(r.poll(t(10000), &key(), false, false).unwrap())[22],
            1
        );
        let mut r = Reporter::restore(&snapshot).unwrap();
        r.observe(t(0), Some(RELAY), false);
        assert_eq!(bytes(r.poll(t(0), &key(), false, false).unwrap())[22], 1);
        assert_eq!(r.complete(t(0), Reply::Accepted(other())), Some(other()));
        for n in [number(), other()] {
            assert!(r.change(t(1)));
            assert!(r.poll(t(1), &key(), false, false).is_some());
            r.complete(t(1), Reply::Accepted(n));
        }
        assert!(!r.change(t(DAY - 1)));
        assert!(r.change(t(DAY)));
    }
    #[test]
    fn corrected_clock_and_later_signatures() {
        let mut r = ready();
        assert!(r.change(t(0)));
        assert!(r.poll(t(0), &key(), false, false).is_some());
        for (now, reply, suggested) in [
            (0, Reply::Clock(4000), 4000),
            (1000, Reply::Conflict(4100), 4100),
        ] {
            r.complete(t(now), reply);
            assert!(r.poll(t(now + 999), &key(), true, true).is_none());
            let data = r.poll(t(now + 1000), &key(), false, false).unwrap();
            assert_eq!(bytes(data.clone())[22], 2);
            assert_eq!(signed_at(data), suggested);
        }
        r.complete(t(2000), Reply::Accepted(other()));
        r.observe(t(3000), Some(OTHER), false);
        assert_eq!(
            signed_at(r.poll(t(33000), &key(), false, false).unwrap()),
            35100
        );
    }
    #[test]
    fn edge_errors_are_unavailable_and_do_not_repeat_change() {
        for response in [
            b"error code: 1015".as_slice(),
            br#"{"error":"rate limited"}"#,
            br#"{"code":1015}"#,
        ] {
            let reply = Reply::parse(429, response, Some(7));
            assert_eq!(reply, Reply::Unavailable(7000));
            let mut r = ready();
            assert!(r.change(t(0)));
            assert!(r.poll(t(0), &key(), true, true).is_some());
            r.complete(t(0), reply);
            assert!(r.poll(t(9999), &key(), true, true).is_none());
            assert_eq!(bytes(r.poll(t(10000), &key(), true, true).unwrap())[22], 1);
        }
        let mut r = ready();
        assert!(r.change(t(0)));
        assert!(r.poll(t(0), &key(), true, true).is_some());
        r.complete(t(0), Reply::parse(429, br#"{"error":"limited"}"#, Some(13)));
        assert!(r.poll(t(12999), &key(), true, true).is_none());
        assert_eq!(bytes(r.poll(t(13000), &key(), true, true).unwrap())[22], 2);
    }
    #[test]
    fn exponential_backoff_and_bad_request() {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        let mut now = 0;
        for delay in [10, 20, 40, 80, 160, 320, 600, 600] {
            assert!(r.poll(t(now), &key(), true, false).is_some());
            r.complete(t(now), Reply::Unavailable(0));
            now += delay * 1000;
            assert!(r.poll(t(now - 1), &key(), true, true).is_none());
        }
        assert!(r.poll(t(now), &key(), false, false).is_none());
        assert!(r.poll(t(now), &key(), true, true).is_some());
        r.complete(t(now), Reply::BadRequest);
        assert!(r.poll(t(now + DAY), &key(), true, true).is_none());
    }
}
