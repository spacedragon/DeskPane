//! Single-flight background reporter. Persist snapshot before sending any report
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
        let delay = retry_seconds
            .unwrap_or_default()
            .saturating_mul(1000)
            .min(DAY);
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
            (429, _, _) if retry_seconds.is_none() => Self::Unavailable(15_000),
            _ => Self::Unavailable(delay),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    // Number and relay are always the last acknowledged pair. Every write
    // invalidates confirmation before IO, even when the relay later changes back.
    #[serde(default)]
    confirmed: bool,
    number: Option<String>,
    relay: String,
    due: u64,
    // Persist only whether a recovery PUT is needed. A monotonic deadline
    // belongs to this process and never gates an ordinary PUT.
    #[serde(with = "recovery")]
    recover: Option<std::ops::Range<u64>>,
    day: u64,
    moves: u8,
    changes: u8,
    last_move: Option<u64>,
    #[serde(default)]
    put_after: u64,
    #[serde(default)]
    force: bool,
}
mod recovery {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        due: &Option<std::ops::Range<u64>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.serialize_bool(due.is_some())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<std::ops::Range<u64>>, D::Error> {
        Ok(bool::deserialize(d)?.then_some(0..0))
    }
}
/// A single HTTP attempt. Disable transparent retries, especially for change.
pub struct Report {
    pub body: Vec<u8>,
    pub change: bool,
    id: u64,
}
struct Flight {
    relay: String,
    change: bool,
    started: u64,
    id: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    None,
    Changed(Number),
    ChangeFailed,
    ChangeLimited { retry_ms: u64 },
    DailyLimit { retry_ms: u64 },
}
#[derive(Default)]
pub struct Reporter {
    saved: Saved,
    relay: Option<(String, u64)>,
    flight: Option<Flight>,
    serial: u64,
    corrected: bool,
    change: bool,
    blocked_until: u64,
    recovery_bypass: bool,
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
    /// Only an unresolved rotation invalidates the last acknowledged number.
    pub fn usable_number(&self) -> Option<Number> {
        self.saved
            .recover
            .is_none()
            .then(|| self.number())
            .flatten()
    }
    pub fn stale(&self) -> bool {
        self.relay
            .as_ref()
            .is_none_or(|(r, _)| *r != self.saved.relay)
            || !self.saved.confirmed
    }
    /// Connected home relay. None pauses all reports. Set reenabled only
    /// on an explicit switch from disabled to enabled, never on startup.
    pub fn observe(&mut self, now: Time, relay: Option<&str>, reenabled: bool) -> Update {
        let relay = relay.filter(|r| valid(r));
        if relay != self.relay.as_ref().map(|(r, _)| r.as_str()) {
            self.relay = relay.map(|s| (s.to_owned(), now.mono_ms));
            self.blocked_until = 0;
        }
        self.saved.force |= reenabled && self.number().is_some();
        if relay.is_none() && std::mem::take(&mut self.change) {
            return Update::ChangeFailed;
        }
        Update::None
    }
    fn roll_day(&mut self, now: Time) {
        if now.unix_ms / DAY != self.saved.day {
            if self.saved.last_move.is_some_and(|t| t > now.unix_ms) {
                self.saved.last_move = None;
            }
            self.saved.day = now.unix_ms / DAY;
            self.saved.moves = 0;
            self.saved.changes = 0;
        }
    }
    // The longest directory wait ends at the next UTC midnight. Discard
    // an impossible wall deadline after clock correction, even on restart.
    fn waiting(&mut self, now: Time) -> bool {
        if self.saved.put_after.saturating_sub(now.unix_ms) > DAY {
            self.saved.put_after = 0;
        }
        // The directory requires one second before signing with a correction.
        // Leave the pending PUT and its deadlines intact during this wait.
        self.suggestion.is_some_and(|(_, base)| now.mono_ms < base)
            || now.mono_ms < self.next
            || now.unix_ms < self.saved.put_after
    }
    pub fn daily_limit(&mut self, now: Time) -> Option<Update> {
        self.roll_day(now);
        (self.saved.changes >= 3).then_some(Update::DailyLimit {
            retry_ms: DAY - now.unix_ms % DAY,
        })
    }

    /// A false result rejects the click immediately. Poll now on success.
    pub fn change(&mut self, now: Time) -> bool {
        self.roll_day(now);
        if self.waiting(now)
            || self.number().is_none()
            || self.relay.is_none()
            || self.flight.is_some()
            || self.change
            || self.saved.recover.is_some()
            || self.saved.changes >= 3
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
    ) -> Option<Report> {
        self.roll_day(now);
        // A lost completion is ambiguous. Recover a change only by PUT.
        if let Some(f) = self
            .flight
            .as_ref()
            .filter(|f| now.mono_ms.saturating_sub(f.started) >= MINUTE)
        {
            self.finish(now, f.id, Reply::Unavailable(0));
        }
        if self.flight.is_some() || self.waiting(now) {
            return None;
        }
        let (relay, since) = self.relay.as_ref()?;
        let known = self.number().is_some();
        if !known && !active && !created {
            return None;
        }

        let due = known
            && (now.unix_ms >= self.saved.due
                || self.saved.due.saturating_sub(now.unix_ms) > 8 * DAY);
        let stable = created || now.mono_ms.saturating_sub(*since) >= 30_000;
        let moved = relay != &self.saved.relay;
        let move_due = moved
            && self.saved.moves < 24
            && self
                .saved
                .last_move
                .is_none_or(|t| now.unix_ms.saturating_sub(t) >= MINUTE);
        let confirmation_due = !self.saved.confirmed && self.saved.recover.is_none();
        let put_allowed = now.mono_ms >= self.blocked_until;
        let ordinary = put_allowed
            && (!known || self.saved.force || due || (stable && (move_due || confirmation_due)));
        let change = std::mem::take(&mut self.change);
        // Only a hold already in effect at the time of the change can be bypassed.
        let recovery = self
            .saved
            .recover
            .as_mut()
            .filter(|wait| now.mono_ms >= wait.end && (put_allowed || self.recovery_bypass));
        if !change && !ordinary && recovery.is_none() {
            return None;
        }
        self.saved.confirmed = false;
        let time = self.suggestion.map_or(now.unix_ms, |(t, base)| {
            t.saturating_add(now.mono_ms.saturating_sub(base))
        });
        let mut bytes = b"deskpane-directory-v1\0".to_vec();
        bytes.push(if change { 2 } else { 1 });
        bytes.extend(key.public().as_bytes());
        bytes.extend(time.to_be_bytes());
        bytes.extend((relay.len() as u16).to_be_bytes());
        bytes.extend(relay.as_bytes());
        bytes.extend(key.sign(&bytes).to_bytes());
        let mut body = serde_json::json!({"record":URL_SAFE_NO_PAD.encode(bytes)});
        if change {
            self.saved.recover = Some(0..0);
        } else {
            if let Some(wait) = recovery {
                // Seed once, independently of any earlier relay move.
                if !ordinary && !wait.is_empty() {
                    self.backoff = (wait.end - wait.start).min(10 * MINUTE);
                }
                *wait = 0..0;
                self.blocked_until = 0;
            }
            if let Some(n) = self.number() {
                body["number"] = Value::from(n.digits());
            }
        }
        self.serial += 1;
        self.flight = Some(Flight {
            relay: relay.clone(),
            change,
            id: self.serial,
            started: now.mono_ms,
        });
        Some(Report {
            change,
            body: serde_json::to_vec(&body).unwrap(),
            id: self.serial,
        })
    }
    fn unavailable(&mut self, now: Time, delay: u64) {
        let wait = if self.backoff == 0 {
            if delay == 0 {
                10_000
            } else {
                delay
            }
        } else {
            (self.backoff * 2).min(10 * MINUTE).max(delay)
        };
        self.backoff = wait.min(10 * MINUTE);
        self.next = now.mono_ms.saturating_add(wait);
    }
    // Only an accepted report establishes the current mapping. A PUT can
    // resolve an ambiguous change, but a rejected PUT cannot settle it.
    fn confirm(&mut self, now: Time, relay: String, n: Number, change: bool) -> Update {
        let changed = self.number().is_some_and(|old| old != n);
        let changing = self.saved.recover.take().is_some();
        if changing && changed {
            self.saved.changes = self.saved.changes.saturating_add(1);
        }
        if !change {
            if self.saved.number.is_some() && self.saved.relay != relay {
                self.saved.moves = self.saved.moves.saturating_add(1);
                self.saved.last_move = Some(now.unix_ms);
            }
            self.saved.put_after = 0;
            self.saved.force = false;
            self.corrected = false;
            self.backoff = 0;
            self.saved.due = now
                .unix_ms
                .saturating_add(7 * DAY + rand::thread_rng().gen_range(0..DAY));
        }
        self.saved.number = Some(n.digits().to_owned());
        self.saved.relay = relay;
        self.saved.confirmed = true;
        if changed {
            Update::Changed(n)
        } else if changing {
            Update::ChangeFailed
        } else {
            Update::None
        }
    }
    pub fn complete(&mut self, now: Time, report: Report, reply: Reply) -> Update {
        self.finish(now, report.id, reply)
    }
    fn finish(&mut self, now: Time, id: u64, reply: Reply) -> Update {
        let Some(Flight { relay, change, .. }) = self.flight.take_if(|f| f.id == id) else {
            return Update::None;
        };
        self.roll_day(now);
        if change && !matches!(reply, Reply::Accepted(_) | Reply::Unavailable(_)) {
            // This is a definitive rejection of the click itself.
            self.saved.recover = None;
        }
        match reply {
            Reply::Accepted(n) => return self.confirm(now, relay, n, change),
            Reply::Unavailable(delay) if change => {
                let wait = if delay == 0 { 10_000 } else { delay.min(DAY) };
                self.recovery_bypass = now.mono_ms < self.blocked_until;
                self.saved.recover = Some(now.mono_ms..now.mono_ms.saturating_add(wait));
            }
            Reply::Clock(t) | Reply::Conflict(t) => {
                self.suggestion = Some((t, now.mono_ms.saturating_add(1000)));
                if change {
                    return Update::ChangeFailed;
                }
                if self.corrected {
                    self.unavailable(now, 0);
                } else {
                    self.next = now.mono_ms.saturating_add(1000);
                    self.corrected = true;
                }

                self.saved.force = true;
            }
            Reply::BadRequest => {
                if change {
                    return Update::ChangeFailed;
                }
                if self
                    .relay
                    .as_ref()
                    .is_some_and(|(current, _)| *current == relay)
                {
                    // Do not repeat a malformed report. Allow a fresh one
                    // at the next weekly renewal even on a stable relay.
                    let remaining = self.saved.due.saturating_sub(now.unix_ms);
                    let wait = if (1..=8 * DAY).contains(&remaining) {
                        remaining
                    } else {
                        7 * DAY + rand::thread_rng().gen_range(0..DAY)
                    };
                    self.recovery_bypass = false;
                    self.blocked_until = now.mono_ms.saturating_add(wait);
                }
            }
            Reply::Limited(delay) => {
                let wait = if delay == 0 { MINUTE } else { delay.min(DAY) };
                if change {
                    return Update::ChangeLimited { retry_ms: wait };
                }
                self.saved.put_after = now.unix_ms.saturating_add(wait);
                self.next = now.mono_ms.saturating_add(wait);
                self.saved.force = true;
            }
            Reply::Unavailable(delay) => self.unavailable(now, delay.min(DAY)),
        }
        Update::None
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
    fn body(data: Report) -> Value {
        serde_json::from_slice(&data.body).unwrap()
    }
    fn bytes(data: Report) -> Vec<u8> {
        URL_SAFE_NO_PAD
            .decode(body(data)["record"].as_str().unwrap())
            .unwrap()
    }
    fn signed_at(data: Report) -> u64 {
        u64::from_be_bytes(bytes(data)[55..63].try_into().unwrap())
    }
    impl Reporter {
        fn respond(&mut self, now: Time, reply: Reply) -> Update {
            self.finish(now, self.flight.as_ref().unwrap().id, reply)
        }
    }
    fn ready() -> Reporter {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        assert!(r.poll(t(0), &key(), true, true).is_some());
        r.respond(t(0), Reply::Accepted(number()));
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
            r.respond(now, Reply::Accepted(number()));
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
        assert_eq!(
            r.respond(t(due), Reply::Accepted(other())),
            Update::Changed(other())
        );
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
            r.respond(t(now + 30_000), Reply::Accepted(number()));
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
        r.respond(t(0), Reply::Unavailable(0));
        assert!(!r.change(t(0)));
        assert!(r.poll(t(9999), &key(), false, false).is_none());
        assert_eq!(
            bytes(r.poll(t(10000), &key(), false, false).unwrap())[22],
            1
        );
        let mut r = Reporter::restore(&snapshot).unwrap();
        r.observe(t(0), Some(RELAY), false);
        assert_eq!(bytes(r.poll(t(0), &key(), false, false).unwrap())[22], 1);
        assert_eq!(
            r.respond(t(0), Reply::Accepted(other())),
            Update::Changed(other())
        );
        for n in [number(), other()] {
            assert!(r.change(t(1)));
            assert!(r.poll(t(1), &key(), false, false).is_some());
            r.respond(t(1), Reply::Accepted(n));
        }
        assert!(!r.change(t(DAY - 1)));
        assert_eq!(r.daily_limit(t(DAY - 1)), Some(Update::DailyLimit { retry_ms: 1 }));
        assert_eq!(r.daily_limit(t(DAY)), None);
        assert!(r.change(t(DAY)));
    }
    #[test]
    fn corrected_clock_and_later_signatures() {
        let mut r = ready();
        assert!(r.change(t(0)));
        assert!(r.poll(t(0), &key(), false, false).is_some());
        assert_eq!(r.respond(t(0), Reply::Clock(4000)), Update::ChangeFailed);
        assert!(r.poll(t(999), &key(), true, true).is_none());
        assert!(r.change(t(1000)));
        assert_eq!(
            signed_at(r.poll(t(1000), &key(), false, false).unwrap()),
            4000
        );
        r.respond(t(1000), Reply::Accepted(other()));
        r.observe(t(3000), Some(OTHER), false);
        assert_eq!(
            signed_at(r.poll(t(33000), &key(), false, false).unwrap()),
            36000
        );
        r.respond(t(33000), Reply::Conflict(41000));
        assert!(r.poll(t(33999), &key(), false, false).is_none());
        assert_eq!(
            signed_at(r.poll(t(34000), &key(), false, false).unwrap()),
            41000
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
            r.respond(t(0), reply);
            assert!(r.poll(t(6999), &key(), true, true).is_none());
            assert_eq!(bytes(r.poll(t(7000), &key(), true, true).unwrap())[22], 1);
        }
        let mut r = ready();
        assert!(r.change(t(0)));
        assert!(r.poll(t(0), &key(), true, true).is_some());
        assert_eq!(
            r.respond(t(0), Reply::parse(429, br#"{"error":"limited"}"#, Some(13))),
            Update::ChangeLimited { retry_ms: 13000 }
        );
        // A newly created code can prompt a confirmation PUT even before
        // the rejected change would be eligible again.
        assert_eq!(bytes(r.poll(t(12999), &key(), true, true).unwrap())[22], 1);
        assert_eq!(r.respond(t(12999), Reply::Accepted(number())), Update::None);
        assert!(r.poll(t(13000), &key(), true, true).is_none());
    }
    #[test]
    fn exponential_backoff_and_bad_request() {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        let mut now = 0;
        for delay in [10, 20, 40, 80, 160, 320, 600, 600] {
            assert!(r.poll(t(now), &key(), true, false).is_some());
            r.respond(t(now), Reply::Unavailable(0));
            now += delay * 1000;
            assert!(r.poll(t(now - 1), &key(), true, true).is_none());
        }
        assert!(r.poll(t(now), &key(), false, false).is_none());
        assert!(r.poll(t(now), &key(), true, true).is_some());
        r.respond(t(now), Reply::BadRequest);
        assert!(r.poll(t(now + DAY), &key(), true, true).is_none());
    }
    #[test]
    fn regression_cancel_change() {
        let mut r = ready();
        assert!(r.change(t(0)));
        r.poll(t(0), &key(), false, false).unwrap();
        r.respond(t(0), Reply::Limited(DAY));
        r.observe(t(0), Some(OTHER), false);
        assert_eq!(
            bytes(r.poll(t(MINUTE), &key(), false, false).unwrap())[22],
            1
        );
        r.respond(t(MINUTE), Reply::Accepted(number()));
        assert!(r.poll(t(DAY), &key(), false, false).is_none());
    }
    #[test]
    fn regression_restart_limit() {
        let mut r = ready();
        r.observe(t(0), Some(OTHER), true);
        r.poll(t(0), &key(), true, true).unwrap();
        r.respond(t(0), Reply::Limited(DAY));
        let mut r = Reporter::restore(&r.snapshot()).unwrap();
        r.observe(t(0), Some(OTHER), true);
        assert!(r.poll(t(DAY - 1), &key(), false, false).is_none());
        assert!(r.poll(t(DAY), &key(), false, false).is_some());
    }
    #[test]
    fn regression_expired_before_retry() {
        for reply in [
            Reply::Clock(100),
            Reply::Conflict(100),
            Reply::Limited(1000),
        ] {
            let mut r = Reporter::default();
            r.observe(t(0), Some(RELAY), false);
            r.poll(t(0), &key(), true, true).unwrap();
            r.respond(t(0), reply);
            assert!(r.poll(t(1000), &key(), false, false).is_none());
            assert!(r.poll(t(1000), &key(), true, true).is_some());
        }
    }
    #[test]
    fn regression_clock_reset() {
        let mut r = Reporter::default();
        let far = Time {
            mono_ms: 0,
            unix_ms: 400 * DAY,
        };
        r.observe(far, Some(RELAY), false);
        r.poll(far, &key(), true, true).unwrap();
        r.respond(far, Reply::Accepted(number()));
        r.saved.changes = 3;
        assert!(r.poll(t(9 * DAY), &key(), false, false).is_some());
        assert_eq!(r.saved.changes, 0);
    }
    #[test]
    fn regression_clock_loop() {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        let mut sent = 0;
        for s in 0..600 {
            if r.poll(t(s * 1000), &key(), true, false).is_some() {
                sent += 1;
                r.respond(t(s * 1000), Reply::Clock(s * 1000));
            }
        }
        eprintln!("reports in ten minutes: {sent}");
        assert!(sent <= 20, "{sent}");
    }
    #[test]
    fn regression_move_outage() {
        let mut r = ready();
        r.observe(t(0), Some(OTHER), false);
        let signing_key = key();
        for s in (0..18000).step_by(10) {
            if r.poll(t(s * 1000), &signing_key, false, false).is_some() {
                r.respond(t(s * 1000), Reply::Unavailable(0));
            }
        }
        assert!(r.poll(t(6 * 60 * MINUTE), &key(), false, false).is_some());
    }
    #[test]
    fn regression_abandoned_report() {
        let mut r = ready();
        assert!(r.change(t(0)));
        drop(r.poll(t(0), &key(), false, false).unwrap());
        assert!(r.poll(t(MINUTE), &key(), false, false).is_none());
        assert_eq!(
            bytes(r.poll(t(2 * MINUTE), &key(), false, false).unwrap())[22],
            1
        );
    }

    #[test]
    fn late_report_does_not_complete_recovery() {
        let mut r = ready();
        assert!(r.change(t(0)));
        let late = r.poll(t(0), &key(), false, false).unwrap();
        assert!(r.poll(t(MINUTE), &key(), false, false).is_none());
        let recovery = r.poll(t(MINUTE + 10000), &key(), false, false).unwrap();
        assert_eq!(
            r.complete(t(MINUTE + 10001), late, Reply::Accepted(other())),
            Update::None
        );
        assert_eq!(r.number(), Some(number()));
        assert_eq!(
            r.complete(t(MINUTE + 10002), recovery, Reply::Accepted(other())),
            Update::Changed(other())
        );
    }
    #[test]
    fn restart_after_refused_change_only_confirms_with_put() {
        let mut r = ready();
        assert!(r.change(t(0)));
        let request = r.poll(t(0), &key(), false, false).unwrap();
        assert_eq!(
            r.complete(t(0), request, Reply::Limited(DAY)),
            Update::ChangeLimited { retry_ms: DAY }
        );
        let mut r = Reporter::restore(&r.snapshot()).unwrap();
        r.observe(t(0), Some(RELAY), false);
        assert_eq!(bytes(r.poll(t(DAY), &key(), false, false).unwrap())[22], 1);
        assert_eq!(r.respond(t(DAY), Reply::Accepted(number())), Update::None);
        r.observe(t(DAY), Some(OTHER), false);
        assert_eq!(
            bytes(r.poll(t(DAY + MINUTE), &key(), false, false).unwrap())[22],
            1
        );
    }
    #[test]
    fn reject_change_during_backoff() {
        for reply in [Reply::Unavailable(0), Reply::Limited(DAY)] {
            let mut r = ready();
            r.observe(t(0), Some(OTHER), true);
            r.poll(t(0), &key(), false, false).unwrap();
            r.respond(t(0), reply);
            assert!(!r.change(t(1)));
            r.observe(t(2), None, false);
            r.observe(t(3), Some(OTHER), true);
            assert_eq!(bytes(r.poll(t(DAY), &key(), false, false).unwrap())[22], 1);
        }
    }
    #[test]
    fn disconnect_cancels_unsent_change() {
        let mut r = ready();
        assert!(r.change(t(0)));
        assert_eq!(r.observe(t(1), None, false), Update::ChangeFailed);
        r.observe(t(2), Some(RELAY), true);
        assert_eq!(bytes(r.poll(t(2), &key(), false, false).unwrap())[22], 1);
    }
    #[test]
    fn corrected_clock_drops_put_deadline() {
        let far = Time {
            mono_ms: 0,
            unix_ms: 400 * DAY,
        };
        let mut r = Reporter::default();
        r.observe(far, Some(RELAY), false);
        r.poll(far, &key(), true, true).unwrap();
        r.respond(far, Reply::Accepted(number()));
        r.observe(far, Some(OTHER), true);
        r.poll(far, &key(), false, false).unwrap();
        r.respond(far, Reply::Limited(MINUTE));
        assert!(r.poll(t(9 * DAY), &key(), false, false).is_some());
    }
    #[test]
    fn clock_after_backoff_signs_current_time() {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        r.corrected = true;
        r.backoff = 10 * MINUTE;
        r.poll(t(0), &key(), true, true).unwrap();
        r.respond(t(0), Reply::Clock(5000));
        let data = r.poll(t(10 * MINUTE), &key(), true, true).unwrap();
        assert_eq!(signed_at(data), 5000 + 10 * MINUTE - 1000);
    }
    #[test]
    fn failed_changes_notify_the_ui() {
        for reply in [Reply::BadRequest, Reply::Clock(4000), Reply::Unavailable(0)] {
            let mut r = ready();
            assert!(r.change(t(0)));
            r.poll(t(0), &key(), false, false).unwrap();
            let update = match reply {
                Reply::Unavailable(_) => {
                    r.respond(t(0), reply);
                    r.poll(t(10000), &key(), false, false).unwrap();
                    r.respond(t(10000), Reply::Accepted(number()))
                }
                _ => r.respond(t(0), reply),
            };
            assert_eq!(update, Update::ChangeFailed);
        }
    }
    #[test]
    fn edge_backoff_doubles_from_first_wait() {
        for (header, first) in [(None, 15000), (Some(7), 7000), (Some(23), 23000)] {
            let mut r = ready();
            assert!(r.change(t(0)));
            r.poll(t(0), &key(), false, false).unwrap();
            let mut now = 0;
            for delay in [first, first * 2] {
                r.respond(t(now), Reply::parse(429, b"error code: 1015", header));
                now += delay;
                assert!(r.poll(t(now - 1), &key(), false, false).is_none());
                assert_eq!(bytes(r.poll(t(now), &key(), false, false).unwrap())[22], 1);
            }
        }
    }

    #[test]
    fn offline_change_rejection_never_rotates_after_reconnect() {
        for reply in [Reply::Clock(5000), Reply::Conflict(5000)] {
            let mut r = ready();
            assert!(r.change(t(0)));
            assert_eq!(bytes(r.poll(t(0), &key(), false, false).unwrap())[22], 2);
            r.observe(t(1), None, false);
            assert_eq!(r.respond(t(2), reply), Update::ChangeFailed);
            r.observe(t(DAY), Some(RELAY), false);
            assert!(r.poll(t(DAY), &key(), false, false).is_none());
            assert!(r.change(t(DAY)));
            let data = bytes(r.poll(t(DAY), &key(), false, false).unwrap());
            assert_eq!(data[22], 2);
            assert_eq!(
                u64::from_be_bytes(data[55..63].try_into().unwrap()),
                5000 + DAY - 1002
            );
        }
    }
    #[test]
    fn change_cannot_consume_pending_put() {
        for reply in [
            Reply::Limited(DAY),
            Reply::BadRequest,
            Reply::Clock(3000),
            Reply::Conflict(3000),
            Reply::Accepted(other()),
            Reply::Unavailable(15000),
        ] {
            let mut r = ready();
            r.observe(t(0), Some(RELAY), true);
            r.poll(t(0), &key(), false, false).unwrap();
            r.respond(t(0), Reply::Limited(MINUTE));
            assert!(r.change(t(MINUTE)));
            assert_eq!(
                bytes(r.poll(t(MINUTE), &key(), false, false).unwrap())[22],
                2
            );
            let signing_at = if matches!(reply, Reply::Clock(_) | Reply::Conflict(_)) {
                MINUTE + 1000
            } else {
                MINUTE
            };
            let before = (
                r.saved.force,
                r.next,
                r.backoff,
                r.saved.put_after,
                r.saved.due,
            );
            r.respond(t(MINUTE), reply);
            assert_eq!(
                (
                    r.saved.force,
                    r.next,
                    r.backoff,
                    r.saved.put_after,
                    r.saved.due
                ),
                before
            );
            assert_eq!(
                bytes(r.poll(t(signing_at), &key(), false, false).unwrap())[22],
                1
            );
        }
    }
    #[test]
    fn randomized_clicks_are_single_use_and_puts_survive() {
        use rand::{rngs::StdRng, SeedableRng};
        let mut rng = StdRng::seed_from_u64(90);
        let key = key();
        for _ in 0..64 {
            let mut r = ready();
            r.observe(t(0), Some(RELAY), true);
            r.poll(t(0), &key, false, false).unwrap();
            r.respond(t(0), Reply::Limited(1000));
            let mut clicked = false;
            let mut put = false;
            for step in 1..=20 {
                let now = t(step * 1000);
                match rng.gen_range(0..6) {
                    0 => {
                        r.observe(now, None, false);
                        clicked = false;
                    }
                    1 => {
                        r.observe(now, Some(RELAY), false);
                    }
                    2 | 3 if r.change(now) => clicked = true,
                    _ => {}
                }
                if rng.gen_bool(0.5) {
                    continue;
                }
                if let Some(report) = r.poll(now, &key, false, false) {
                    let op = bytes(report)[22];
                    if op == 1 {
                        put = true;
                        break;
                    }
                    assert_eq!(op, 2);
                    assert!(std::mem::take(&mut clicked));
                    let reply = match rng.gen_range(0..6) {
                        0 => Reply::Limited(DAY),
                        1 => Reply::BadRequest,
                        2 => Reply::Clock(10000),
                        3 => Reply::Conflict(10000),
                        4 => Reply::Unavailable(0),
                        _ => Reply::Accepted(other()),
                    };
                    r.respond(now, reply);
                }
            }
            if !put {
                r.observe(t(DAY), None, false);
                r.observe(t(DAY), Some(RELAY), false);
                assert_eq!(bytes(r.poll(t(DAY), &key, false, false).unwrap())[22], 1);
            }
        }
    }

    #[test]
    fn disconnected_ambiguous_change_recovers_by_put() {
        let mut r = ready();
        assert!(r.change(t(0)));
        r.poll(t(0), &key(), false, false).unwrap();
        r.observe(t(1), None, false);
        assert_eq!(r.respond(t(2), Reply::Unavailable(0)), Update::None);
        assert!(r.poll(t(DAY), &key(), false, false).is_none());
        r.observe(t(DAY), Some(RELAY), false);
        assert_eq!(bytes(r.poll(t(DAY), &key(), false, false).unwrap())[22], 1);
    }
    #[test]
    fn reenable_put_survives_timeout() {
        let mut r = ready();
        r.observe(t(0), Some(RELAY), true);
        r.poll(t(0), &key(), false, false).unwrap();
        r.respond(t(0), Reply::Unavailable(0));
        assert!(r.poll(t(9999), &key(), false, false).is_none());
        assert_eq!(
            bytes(r.poll(t(10000), &key(), false, false).unwrap())[22],
            1
        );
        r.respond(t(10000), Reply::Accepted(number()));
        assert!(r.poll(t(10001), &key(), false, false).is_none());
    }
    #[test]
    fn reenable_put_survives_restart() {
        let mut r = ready();
        r.observe(t(0), Some(RELAY), true);
        r.poll(t(0), &key(), false, false).unwrap();
        r.respond(t(0), Reply::Limited(MINUTE));
        let mut r = Reporter::restore(&r.snapshot()).unwrap();
        r.observe(t(0), Some(RELAY), false);
        assert!(r.poll(t(MINUTE - 1), &key(), false, false).is_none());
        assert_eq!(
            bytes(r.poll(t(MINUTE), &key(), false, false).unwrap())[22],
            1
        );
    }
    #[test]
    fn successful_change_remembers_relay_without_renewing() {
        let mut r = ready();
        let due = r.saved.due;
        r.observe(t(1), Some(OTHER), false);
        assert!(r.change(t(1)));
        r.poll(t(1), &key(), false, false).unwrap();
        r.respond(t(1), Reply::Accepted(other()));
        assert_eq!(r.saved.due, due);
        assert!(!r.stale());
        r.observe(t(2), Some(RELAY), false);
        assert!(r.stale());
        assert!(r.poll(t(30001), &key(), false, false).is_none());
        assert_eq!(
            bytes(r.poll(t(30002), &key(), false, false).unwrap())[22],
            1
        );
    }
    #[test]
    fn correction_gates_signing_without_rescheduling_the_put() {
        for reply in [Reply::Clock(10000), Reply::Conflict(10000)] {
            let mut r = ready();
            r.observe(t(0), Some(RELAY), true);
            assert!(r.change(t(0)));
            r.poll(t(0), &key(), false, false).unwrap();
            assert_eq!(r.respond(t(0), reply), Update::ChangeFailed);
            assert!(!r.change(t(999)));
            assert!(r.poll(t(999), &key(), false, false).is_none());
            let data = bytes(r.poll(t(1000), &key(), false, false).unwrap());
            assert_eq!(data[22], 1);
            assert_eq!(u64::from_be_bytes(data[55..63].try_into().unwrap()), 10000);
        }
    }
    #[test]
    fn late_bad_request_does_not_block_current_relay() {
        let mut r = ready();
        r.observe(t(0), Some(RELAY), true);
        let first = r.poll(t(0), &key(), false, false).unwrap();
        r.observe(t(1), Some(OTHER), true);
        r.complete(t(2), first, Reply::BadRequest);
        let data = bytes(r.poll(t(3), &key(), false, false).unwrap());
        assert_eq!(&data[65..data.len() - 64], OTHER.as_bytes());
    }
    #[test]
    fn recovery_on_unstable_relay_keeps_edge_backoff() {
        let mut r = ready();
        r.observe(t(0), Some(OTHER), false);
        assert!(r.change(t(0)));
        assert_eq!(bytes(r.poll(t(0), &key(), false, false).unwrap())[22], 2);
        for at in [0, 15000] {
            r.respond(t(at), Reply::parse(429, b"error code: 1015", None));
            let deadline = if at == 0 { 15000 } else { 45000 };
            assert!(r.poll(t(deadline - 1), &key(), false, false).is_none());
            assert_eq!(
                bytes(r.poll(t(deadline), &key(), false, false).unwrap())[22],
                1
            );
        }
    }

    #[test]
    fn lost_move_reply_requires_confirmation_back_on_original_relay() {
        for restart in [false, true] {
            let mut r = ready();
            r.observe(t(0), Some(OTHER), false);
            let report = r.poll(t(30000), &key(), false, false).unwrap();
            if restart {
                r = Reporter::restore(&r.snapshot()).unwrap();
            } else {
                r.complete(t(30000), report, Reply::Unavailable(0));
            }
            r.observe(t(30001), Some(RELAY), false);
            assert!(r.stale());
            assert!(r.poll(t(60000), &key(), false, false).is_none());
            let data = bytes(r.poll(t(60001), &key(), false, false).unwrap());
            assert_eq!(data[22], 1);
            assert_eq!(&data[65..data.len() - 64], RELAY.as_bytes());
            r.respond(t(60001), Reply::Accepted(number()));
            assert!(!r.stale());
        }
    }
    #[test]
    fn rejected_put_cannot_resolve_lost_change() {
        for restart in [false, true] {
            let mut r = ready();
            assert!(r.change(t(0)));
            r.poll(t(0), &key(), false, false).unwrap();
            r.respond(t(0), Reply::Unavailable(0));
            r.observe(t(1), Some(OTHER), false);
            let report = r.poll(t(10000), &key(), false, false).unwrap();
            r.observe(t(10001), Some(RELAY), false);
            assert_eq!(
                r.complete(t(10002), report, Reply::BadRequest),
                Update::None
            );
            if restart {
                r = Reporter::restore(&r.snapshot()).unwrap();
                r.observe(t(10003), Some(RELAY), false);
            }
            assert!(!r.change(t(MINUTE)));
            assert_eq!(
                bytes(r.poll(t(MINUTE), &key(), false, false).unwrap())[22],
                1
            );
            assert_eq!(
                r.respond(t(MINUTE), Reply::Accepted(other())),
                Update::Changed(other())
            );
            assert!(!r.stale());
        }
    }

    #[test]
    fn simulated_directory_converges_after_loss() {
        use rand::{rngs::StdRng, SeedableRng};
        let mut rng = StdRng::seed_from_u64(0x90);
        let key = key();
        for _ in 0..64 {
            let mut r = ready();
            let mut server = (number(), RELAY);
            let mut current = RELAY;
            let mut click = false;
            for i in 1..=40 {
                let now = t(i * 35000);
                if rng.gen_bool(0.3) {
                    current = if current == RELAY { OTHER } else { RELAY };
                    r.observe(now, Some(current), false);
                }
                if rng.gen_bool(0.2) {
                    r = Reporter::restore(&r.snapshot()).unwrap();
                    r.observe(now, Some(current), false);
                    click = false;
                }
                if rng.gen_bool(0.25) && r.change(now) {
                    click = true;
                }
                let Some(req) = r.poll(now, &key, false, false) else {
                    continue;
                };
                assert!(r.stale());
                let data = bytes(req);
                assert_eq!(&data[65..data.len() - 64], current.as_bytes());
                if data[22] == 2 {
                    assert!(std::mem::take(&mut click));
                } else {
                    assert_eq!(data[22], 1);
                }
                let reply = if rng.gen_bool(0.2) {
                    Reply::Limited(MINUTE)
                } else {
                    if data[22] == 2 {
                        server.0 = if server.0 == number() {
                            other()
                        } else {
                            number()
                        };
                    }
                    server.1 = current;
                    Reply::Accepted(server.0)
                };
                match rng.gen_range(0..4) {
                    0 => {
                        r = Reporter::restore(&r.snapshot()).unwrap();
                        r.observe(now, Some(current), false);
                    }
                    1 => {
                        r.respond(now, Reply::Unavailable(0));
                    }
                    _ => {
                        r.respond(now, reply);
                    }
                }
                if !r.stale() {
                    assert_eq!((r.number().unwrap(), current), server);
                }
            }
            let now = t(2 * DAY);
            if let Some(req) = r.poll(now, &key, false, false) {
                let data = bytes(req);
                assert_eq!(data[22], 1);
                assert_eq!(&data[65..data.len() - 64], current.as_bytes());
                server.1 = current;
                r.respond(now, Reply::Accepted(server.0));
            }
            assert!(!r.stale());
            assert_eq!((r.number().unwrap(), current), server);
        }
    }
    #[test]
    fn review_renewal_keeps_last_number() {
        let mut r = ready();
        let due = r.saved.due;
        r.poll(t(due), &key(), false, false).unwrap();
        assert_eq!(r.usable_number(), Some(number()));
        r.respond(t(due), Reply::Unavailable(0));
        assert!(r.stale());
        assert_eq!(r.usable_number(), Some(number()));
        let now = t(due + 10_000);
        r.poll(now, &key(), false, false).unwrap();
        r.respond(now, Reply::Accepted(number()));
        assert!(r.change(now));
        r.poll(now, &key(), false, false).unwrap();
        r.respond(now, Reply::Unavailable(0));
        assert_eq!(r.usable_number(), None);
        assert_eq!(
            Reporter::restore(&r.snapshot()).unwrap().usable_number(),
            None
        );
    }

    #[test]
    fn bad_put_allows_click_and_recovery() {
        let mut r = ready();
        r.observe(t(1), Some(RELAY), true);
        r.poll(t(1), &key(), false, false).unwrap();
        r.respond(t(1), Reply::BadRequest);
        assert!(r.poll(t(2), &key(), true, true).is_none());
        check_recovery_schedule(r, 2);
    }

    #[test]
    fn a_newer_bad_move_holds_the_pending_recovery() {
        let mut r = ready();
        r.observe(t(0), Some(OTHER), false);
        assert!(r.change(t(0)));
        assert!(r.poll(t(0), &key(), false, false).unwrap().change);
        r.respond(t(0), Reply::parse(429, b"error code: 1015", Some(120)));
        assert!(!r.poll(t(30_000), &key(), false, false).unwrap().change);
        r.respond(t(30_000), Reply::BadRequest);
        for time in [120_000, r.blocked_until - 1] {
            assert!(r.poll(t(time), &key(), true, true).is_none());
        }
        assert!(r.usable_number().is_none());
        assert!(!r.poll(t(r.blocked_until), &key(), false, false).unwrap().change);
    }

    #[test]
    fn bad_recovery_put_is_not_repeated() {
        let mut r = ready();
        assert!(r.change(t(0)));
        r.poll(t(0), &key(), false, false).unwrap();
        r.respond(t(0), Reply::Unavailable(0));
        assert!(!r.poll(t(10_000), &key(), false, false).unwrap().change);
        r.respond(t(10_000), Reply::BadRequest);
        assert!(r.poll(t(10_001), &key(), true, true).is_none());
        assert!(r.usable_number().is_none());
    }

    #[test]
    fn recovery_ignores_backoff_from_a_failed_move() {
        for delay in [10_000, 300_000] {
            let mut r = ready();
            r.observe(t(0), Some(OTHER), false);
            r.poll(t(30_000), &key(), false, false).unwrap();
            r.respond(t(30_000), Reply::Unavailable(delay));
            r.observe(t(30_001), Some(RELAY), false);
            check_recovery_schedule(r, 30_000 + delay);
        }
    }

    fn check_recovery_schedule(mut r: Reporter, start: u64) {
        let at = |ms| t(start + ms);
        assert!(r.change(at(0)));
        assert!(r.poll(at(0), &key(), false, false).unwrap().change);
        for (sent, due) in [(0, 120_000), (120_000, 360_000)] {
            r.respond(at(sent), Reply::parse(429, b"error code: 1015", Some(120)));
            assert!(!r.change(at(sent + 1)));
            for early in [sent + 1, sent + (due - sent) / 2, due - 1] {
                assert!(r.poll(at(early), &key(), false, false).is_none());
            }
            assert!(!r.poll(at(due), &key(), false, false).unwrap().change);
            assert!(r.poll(at(due), &key(), false, false).is_none());
        }
        r.respond(at(360_000), Reply::Accepted(number()));
        assert!(r.poll(at(360_001), &key(), false, false).is_none());
    }

    #[test]
    fn review_bad_request_expires_at_renewal() {
        let mut r = ready();
        let due = r.saved.due;
        r.observe(t(1), Some(RELAY), true);
        r.poll(t(1), &key(), false, false).unwrap();
        r.respond(t(1), Reply::BadRequest);
        assert!(r.poll(t(due - 1), &key(), true, true).is_none());
        r.poll(t(due), &key(), false, false).unwrap();
        r.respond(t(due), Reply::BadRequest);
        assert!(r.poll(t(due + DAY), &key(), true, true).is_none());
        assert!(r.poll(t(due + 8 * DAY), &key(), false, false).is_some());
    }

    #[test]
    fn review_retry_after_is_bounded() {
        for reply in [Reply::Limited(u64::MAX), Reply::Unavailable(u64::MAX)] {
            let mut r = ready();
            r.observe(t(0), Some(RELAY), true);
            r.poll(t(0), &key(), false, false).unwrap();
            r.respond(t(0), reply);
            assert!(r.poll(t(DAY - 1), &key(), true, true).is_none());
            assert!(r.poll(t(DAY), &key(), true, true).is_some());
        }
    }
}
