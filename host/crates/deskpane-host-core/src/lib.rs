//! In-memory policy for a single host. Mutate under the host state lock.
//! Run OPAQUE, disk writes, session cleanup and directory IO outside that lock.
mod desktop;
pub mod directory;
use deskpane_code::{Code, Number, Purpose};
pub use desktop::*;
use rand::{rngs::OsRng, RngCore};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use zeroize::Zeroizing;

pub type Key = [u8; 32];
pub use deskpane_code::Attempt;
#[derive(Clone, Default)]
pub struct Token(pub Zeroizing<[u8; 32]>);
const MINUTE: u64 = 60_000;
const LIFE: u64 = 10 * MINUTE;
const GAP: u64 = 5 * MINUTE;

#[derive(Clone, Copy, Default)]
pub struct Time {
    pub mono_ms: u64,
    pub unix_ms: u64,
}
impl Time {
    fn elapsed(self, start: Self) -> u64 {
        self.mono_ms
            .saturating_sub(start.mono_ms)
            .max(self.unix_ms.saturating_sub(start.unix_ms))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Id(u64);
pub enum Entry {
    Lan,
    Number(Number),
    Pass([u8; 32]),
}
pub struct Start {
    pub peer: Key,
    pub attempt: Attempt,
    pub retry: bool,
    /// Classified by the host for this connection.
    pub outside: bool,
    pub entry: Entry,
}
impl Start {
    /// Extract the wire fields. Peer and path come from the authenticated QUIC connection.
    pub fn from_request(
        request: &deskpane_code::Request,
        peer: Key,
        outside: bool,
    ) -> Result<Self, Error> {
        use deskpane_protocol::code::Entry as Wire;
        let entry = match request.entry() {
            Some(Wire::Number(s)) => {
                Entry::Number(Number::canonical(s).map_err(|_| Error::Refused)?)
            }
            Some(Wire::Pass(p)) => Entry::Pass(p.0),
            None => Entry::Lan,
        };
        let retry = request.retry_key();
        if retry.is_some_and(|k| *k.as_bytes() != peer) {
            return Err(Error::Refused);
        }
        Ok(Self {
            peer,
            attempt: request.attempt(),
            retry: retry.is_some(),
            outside,
            entry,
        })
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Refused,
    RetryUnknown,
    Busy,
    WaitForSave,
    Used,
    Full,
    DirectRequired,
}
struct Record {
    id: Id,
    born: Time,
    code: Code,
    purpose: Purpose,
    audio: bool,
}
struct Current {
    failures: u8,
    record: Arc<Record>,
    total: u8,
    outside: u8,
    used: bool,
}
struct Claim {
    credential: Option<Arc<deskpane_code::Kept>>,
    record: Arc<Record>,
    peer: Key,
    device: Key,
    attempt: Attempt,
}
impl Claim {
    fn matches(&self, s: &Start) -> bool {
        self.attempt == s.attempt && (self.peer == s.peer || self.device == s.peer)
    }
}
struct Pending {
    claim: Claim,
    withdrawn: bool,
}
struct Kept {
    claim: Claim,
    token: Token,
    since: Time,
    failures: u8,
}
#[derive(Default)]
struct Gate {
    starts: VecDeque<u64>,
    running: u8,
}

/// Complete every exchange once, including unknown-user responses and disconnects.
#[must_use]
pub struct Exchange {
    retry: Option<Arc<deskpane_code::Kept>>,
    start: Start,
    epoch: u64,
    record: Option<Arc<Record>>,
}
impl Exchange {
    pub fn retry_credential(&self) -> Option<&deskpane_code::Kept> {
        self.retry.as_deref()
    }
    pub fn credential(&self) -> Option<(&Code, Purpose)> {
        self.record.as_ref().map(|r| (&r.code, r.purpose))
    }
}
/// Supply only after successful KE3. Identity includes any verified app device proof.
struct Proof {
    identity: Key,
    name: String,
    desktop_capable: bool,
    admission: Option<deskpane_code::Admission>,
}
#[must_use]
pub struct Verified {
    claim: Claim,
    name: String,
    desktop_capable: bool,
}
#[must_use]
pub enum Outcome {
    Wait(Verified),
    Save {
        id: Id,
        device: Key,
        name: String,
    },
    Granted {
        purpose: Purpose,
        token: Token,
    },
    /// Lock out immediately. Report completion only after durable removal.
    Withdraw(Key),
}

#[derive(Default)]
pub struct Host {
    serial: u64,
    epoch: u64,
    disabled: bool,
    current: Option<Current>,
    pending: Option<Pending>,
    kept: HashMap<Attempt, Kept>,
    paired: HashSet<Key>,
    guests: HashMap<Key, Guest>,
    gates: [Gate; 2],
    passes: HashMap<[u8; 32], Time>,
    desktop: Desktop,
}
impl Host {
    fn id(&mut self) -> Id {
        self.serial += 1;
        Id(self.serial)
    }
    pub fn tick(&mut self, now: Time) {
        self.passes.retain(|_, t| now.elapsed(*t) < MINUTE);
        self.guests
            .retain(|_, g| g.disconnected.is_none_or(|t| now.elapsed(t) <= GAP));
        self.kept.retain(|_, k| match k.claim.record.purpose {
            Purpose::Temporary => self.guests.contains_key(&k.claim.device),
            Purpose::LongTerm => {
                now.elapsed(k.since) < GAP || now.elapsed(k.claim.record.born) < LIFE
            }
        });
        if self
            .current
            .as_ref()
            .is_some_and(|c| now.elapsed(c.record.born) >= LIFE)
        {
            self.current = None;
        }
    }
    pub fn create(
        &mut self,
        now: Time,
        purpose: Purpose,
        audio: bool,
    ) -> Result<(Id, &Code), Error> {
        self.tick(now);
        if self.disabled || (purpose == Purpose::LongTerm && self.guest_open()) {
            return Err(Error::Refused);
        }
        let id = self.id();
        let record = Arc::new(Record {
            id,
            born: now,
            code: Code::generate(),
            purpose,
            audio,
        });
        let c = self.current.insert(Current {
            failures: 0,
            record,
            total: 0,
            outside: 0,
            used: false,
        });
        Ok((id, &c.record.code))
    }
    pub fn attempts(&self) -> Option<(u8, u8)> {
        self.current
            .as_ref()
            .filter(|c| !c.used)
            .map(|c| (c.total, c.outside))
    }
    pub fn issue_pass(&mut self, now: Time) -> Result<[u8; 32], Error> {
        self.tick(now);
        if self.disabled {
            return Err(Error::Refused);
        }
        let mut pass = [0; 32];
        OsRng.fill_bytes(&mut pass);
        self.passes.insert(pass, now);
        Ok(pass)
    }
    pub fn begin(
        &mut self,
        now: Time,
        s: Start,
        number: Option<Number>,
    ) -> Result<Exchange, Error> {
        self.tick(now);
        if self.disabled {
            return Err(Error::Refused);
        }
        let gate = &mut self.gates[s.outside as usize];
        gate.starts
            .retain(|t| now.mono_ms.saturating_sub(*t) < MINUTE);
        if gate.running >= 3 || gate.starts.len() >= 20 {
            return Err(Error::Busy);
        }
        let mut retry = None;
        let record = if s.retry {
            if self.pending.as_ref().is_some_and(|p| p.claim.matches(&s)) {
                return Err(Error::WaitForSave);
            }
            let k = self
                .kept
                .get_mut(&s.attempt)
                .filter(|k| k.claim.matches(&s) && k.failures < 5)
                .ok_or(Error::RetryUnknown)?;
            k.failures += 1;
            retry = k.claim.credential.clone();
            Some(k.claim.record.clone())
        } else {
            if self.paired.contains(&s.peer)
                || self.guests.contains_key(&s.peer)
                || self.kept.contains_key(&s.attempt)
                || self.pending.as_ref().is_some_and(|p| {
                    p.claim.attempt == s.attempt
                        || p.claim.peer == s.peer
                        || p.claim.device == s.peer
                })
                || !match s.entry {
                    Entry::Number(n) => Some(n) == number,
                    Entry::Lan => !s.outside,
                    Entry::Pass(pass) => self.passes.remove(&pass).is_some(),
                }
            {
                return Err(Error::Refused);
            }
            self.current
                .as_mut()
                .filter(|c| c.total < 10 && (!s.outside || c.outside < 5))
                .map(|c| {
                    c.total += 1;
                    c.outside += u8::from(s.outside);
                    c.record.clone()
                })
        };
        gate.running += 1;
        gate.starts.push_back(now.mono_ms);
        Ok(Exchange {
            retry,
            start: s,
            epoch: self.epoch,
            record,
        })
    }
    /// None includes timeout, cancellation and invalid proof.
    pub fn finish(
        &mut self,
        now: Time,
        x: Exchange,
        admission: Option<deskpane_code::Admission>,
        room: bool,
    ) -> Result<Outcome, Error> {
        let proof = admission
            .filter(|a| {
                a.attempt == x.start.attempt
                    && x.record.as_ref().is_some_and(|r| r.purpose == a.purpose)
            })
            .map(|a| Proof {
                identity: *a.identity.as_bytes(),
                name: a.name.clone(),
                desktop_capable: true,
                admission: Some(a),
            });
        self.resolve(now, x, proof, room)
    }
    fn resolve(
        &mut self,
        now: Time,
        x: Exchange,
        proof: Option<Proof>,
        room: bool,
    ) -> Result<Outcome, Error> {
        self.tick(now);
        let s = x.start;
        self.gates[s.outside as usize].running -= 1;
        if self.disabled || x.epoch != self.epoch {
            return Err(Error::Refused);
        }
        let Some(proof) = proof else {
            if !s.retry {
                if let Some(c) = self
                    .current
                    .as_mut()
                    .filter(|c| x.record.as_ref().is_some_and(|r| r.id == c.record.id))
                {
                    c.failures += 1;
                    if c.failures == 10 {
                        self.current = None;
                    }
                }
            }
            return Err(Error::Refused);
        };
        let record = x.record.ok_or(Error::Refused)?;
        if s.retry {
            let k = self
                .kept
                .get_mut(&s.attempt)
                .filter(|k| k.claim.record.id == record.id && k.claim.matches(&s))
                .ok_or(Error::RetryUnknown)?;
            k.failures -= 1;
            if proof.identity != s.peer && proof.identity != k.claim.device {
                return Err(Error::Refused);
            }
            return Ok(Outcome::Granted {
                purpose: record.purpose,
                token: k.token.clone(),
            });
        }
        if let Some(c) = self.current.as_mut().filter(|c| c.record.id == record.id) {
            c.total -= 1;
            c.outside -= u8::from(s.outside);
        }
        let credential = proof.admission.map(|a| {
            Arc::new(a.keep(Code::parse(&record.code.grouped()).expect("generated code")))
        });
        self.admit(
            now,
            Verified {
                claim: Claim {
                    credential,
                    record,
                    peer: s.peer,
                    device: proof.identity,
                    attempt: s.attempt,
                },
                name: proof.name,
                desktop_capable: proof.desktop_capable,
            },
            room,
        )
    }
    /// Resume a waiting winner under the lock after the previous write settles.
    pub fn admit(&mut self, now: Time, v: Verified, room: bool) -> Result<Outcome, Error> {
        self.tick(now);
        let a = &v.claim;
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.claim.record.id == a.record.id)
        {
            return Ok(Outcome::Wait(v));
        }
        let c = self
            .current
            .as_ref()
            .filter(|c| c.record.id == a.record.id)
            .ok_or(Error::Refused)?;
        if c.used {
            return Err(Error::Used);
        }
        if self.pending.is_some() {
            return Ok(Outcome::Wait(v));
        }
        if self.kept.contains_key(&a.attempt)
            || self.guests.contains_key(&a.device)
            || self.guests.contains_key(&a.peer)
            || self.paired.contains(&a.peer)
        {
            return Err(Error::Refused);
        }
        match a.record.purpose {
            Purpose::Temporary => {
                if a.device != a.peer {
                    return Err(Error::Refused);
                }
                if !v.desktop_capable {
                    return Err(Error::DirectRequired);
                }
                if self.guests.len() >= 4 {
                    return Err(Error::Full);
                }
                let mut token = Token::default();
                OsRng.fill_bytes(&mut *token.0);
                self.guests.insert(
                    a.peer,
                    Guest {
                        name: v.name,
                        audio: a.record.audio,
                        admitted: now,
                        disconnected: Some(now),
                        taken: false,
                        token: token.clone(),
                    },
                );
                Ok(self.grant(now, v.claim, token))
            }
            Purpose::LongTerm => {
                if !room && !self.paired.contains(&a.device) {
                    return Err(Error::Full);
                }
                let result = Outcome::Save {
                    id: a.record.id,
                    device: a.device,
                    name: v.name,
                };
                self.pending = Some(Pending {
                    claim: v.claim,
                    withdrawn: false,
                });
                Ok(result)
            }
        }
    }
    fn grant(&mut self, now: Time, a: Claim, token: Token) -> Outcome {
        if let Some(c) = self.current.as_mut().filter(|c| c.record.id == a.record.id) {
            c.used = true;
        }
        let purpose = a.record.purpose;
        self.kept.insert(
            a.attempt,
            Kept {
                claim: a,
                token: token.clone(),
                since: now,
                failures: 0,
            },
        );
        Outcome::Granted { purpose, token }
    }
    pub fn saved(&mut self, now: Time, id: Id, token: Option<Token>) -> Result<Outcome, Error> {
        self.tick(now);
        let p = self
            .pending
            .take_if(|p| p.claim.record.id == id)
            .ok_or(Error::Refused)?;
        let Some(token) = token else {
            return Err(Error::Refused);
        };
        let key = p.claim.device;
        self.pairing_changed(key, !p.withdrawn);
        if p.withdrawn {
            return Ok(Outcome::Withdraw(key));
        }
        Ok(self.grant(now, p.claim, token))
    }
    pub fn revoke(&mut self, id: Id) {
        if let Some(p) = self.pending.as_mut().filter(|p| p.claim.record.id == id) {
            p.withdrawn = true;
        }
        if self.current.as_ref().is_some_and(|c| c.record.id == id) {
            self.current = None;
        }
        if let Some(key) = self
            .kept
            .values()
            .find(|k| k.claim.record.id == id && k.claim.record.purpose == Purpose::Temporary)
            .map(|k| k.claim.device)
        {
            self.end_guest(key);
        }
    }
    pub fn set_access(&mut self, on: bool) {
        self.disabled = !on;
        if !on {
            self.epoch += 1;
            self.desktop = Desktop::Free;
            self.current = None;
            self.guests.clear();
            self.passes.clear();
            self.kept
                .retain(|_, k| k.claim.record.purpose == Purpose::LongTerm);
            if let Some(p) = &mut self.pending {
                p.withdrawn = true;
            }
        }
    }
}

#[cfg(test)]
mod tests;
