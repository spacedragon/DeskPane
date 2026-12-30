//! In-memory policy for a single host. Mutate under the host state lock.
//! Run OPAQUE, disk writes, session cleanup and directory IO outside that lock.
mod desktop;
pub mod directory;
use deskpane_code::{Code, Number, Purpose};
use deskpane_protocol::code::Kind;
pub use desktop::*;
use rand::{rngs::OsRng, RngCore};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use zeroize::Zeroizing;

pub type Key = [u8; 32];
pub use deskpane_code::Attempt;
/// No implicit all-zero production token.
/// ```compile_fail
/// let _ = deskpane_host_core::Token::default();
/// ```
#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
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
    pub fn elapsed(self, start: Self) -> u64 {
        self.mono_ms
            .saturating_sub(start.mono_ms)
            .max(self.unix_ms.saturating_sub(start.unix_ms))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Id(u64);
enum Entry {
    Lan,
    Number(Number),
    Pass([u8; 32]),
    /// Found to be good before. A pass counts only once.
    Checked,
}
pub struct Start {
    tag: Option<deskpane_code::RequestTag>,
    /// A random value over TLS, which proves no key.
    peer: Key,
    tls: bool,
    attempt: Attempt,
    retry: bool,
    /// Classified by the host for this connection.
    outside: bool,
    entry: Entry,
}
impl Start {
    pub fn is_retry(&self) -> bool {
        self.retry
    }
    /// Extract the wire fields. Peer and path come from the authenticated connection.
    pub fn from_request(request: &deskpane_code::Request, outside: bool) -> Result<Self, Error> {
        use deskpane_protocol::code::Entry as Wire;
        let entry = match request.entry() {
            Some(Wire::Number(s)) => {
                Entry::Number(Number::canonical(s).map_err(|_| Error::Refused)?)
            }
            Some(Wire::Pass(p)) => Entry::Pass(p.0),
            None => Entry::Lan,
        };
        let peer = request.peer().map_or_else(
            || {
                let mut unknown = [0; 32];
                OsRng.fill_bytes(&mut unknown);
                unknown
            },
            |peer| *peer.as_bytes(),
        );
        Ok(Self {
            tag: Some(request.tag()),
            peer,
            tls: request.over_tls(),
            attempt: request.attempt(),
            retry: request.is_retry(),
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
    outstanding: Vec<Weak<()>>,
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
    tls: bool,
    attempt: Attempt,
}
impl Claim {
    /// Over TLS only the attempt can match. The device is compared after the
    /// proof. The two kinds of connection never repeat each other's results.
    fn matches(&self, s: &Start) -> bool {
        self.attempt == s.attempt
            && self.tls == s.tls
            && (s.tls || self.peer == s.peer || self.device == s.peer)
    }
}
/// Move into the durable writer. Only saved(None) confirms that nothing
/// committed. Dropping this guard requires disk reconciliation.
pub struct SaveGuard(Arc<()>);
#[derive(Debug, PartialEq, Eq)]
pub enum Revocation {
    Done,
    Pending,
    CheckDisk,
}
/// The writer disappeared without reporting whether the pairing committed.
/// Keep the device locked out until the serial writer has checked the disk.
pub struct DiskCheck {
    lease: Arc<()>,
    pub code: Id,
    pub key: Key,
    pub stop: Option<Id>,
    pub withdrawn: bool,
}
pub enum DiskResult {
    Removed,
    /// The serial writer verified the exact record from before this save.
    Restored,
}
struct Checking {
    lease: Weak<()>,
    code: Id,
    key: Key,
    stop: Option<Id>,
    withdrawn: bool,
    previously_paired: bool,
}
struct Pending {
    writer: Weak<()>,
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
    running: Vec<Weak<()>>,
}

/// Dropping the exchange releases its slot but keeps the attempt charged.
#[must_use]
pub struct Exchange {
    original: Arc<()>,
    slot: Arc<()>,
    retry: Option<Arc<deskpane_code::Kept>>,
    start: Start,
    epoch: u64,
    record: Option<Arc<Record>>,
}
impl Exchange {
    pub fn retry_credential(&self) -> Option<&deskpane_code::Kept> {
        self.retry.as_deref()
    }
    /// The attempt whose result this asks for again.
    pub fn retries(&self) -> Option<Attempt> {
        self.start.retry.then_some(self.start.attempt)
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
    original: Arc<()>,
    kind: Kind,
    claim: Claim,
    name: String,
    desktop_capable: bool,
}
#[must_use]
pub enum Outcome {
    Wait(Verified),
    Save {
        guard: SaveGuard,
        kind: Kind,
        device: Key,
        name: String,
    },
    Granted {
        purpose: Purpose,
        token: Token,
    },
    /// Lock out immediately. Report completion only after durable removal.
    Withdraw {
        key: Key,
        stop: Option<Id>,
    },
}

/// Public state of the last offer. Keep no code or token in the receipt.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Receipt {
    #[default]
    Empty,
    Open,
    Used(Key),
    Expired,
    Withdrawn,
    GuestJoined,
    Exhausted,
}

#[derive(Default)]
pub struct Host {
    receipt: Receipt,
    serial: u64,
    epoch: u64,
    disabled: bool,
    current: Option<Current>,
    pending: Option<Pending>,
    disk_checks: VecDeque<Checking>,
    // Tracks fresh exchanges through verification and any wait for another writer.
    originals: HashMap<Attempt, Weak<()>>,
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
    fn reap_writer(&mut self) {
        let Some(p) = self.pending.take_if(|p| p.writer.strong_count() == 0) else {
            return;
        };
        let code = p.claim.record.id;
        self.current.take_if(|c| c.record.id == code);
        let key = p.claim.device;
        let previously_paired = self.paired.contains(&key);
        let stop = self
            .pairing_changed(key, false)
            .expect("removal is unconditional");
        self.disk_checks.push_back(Checking {
            lease: Weak::new(),
            previously_paired,
            code,
            key,
            stop,
            withdrawn: p.withdrawn,
        });
    }
    /// Drain after each state transition. Dropping the handle before completion
    /// makes it available again. The device remains locked throughout.
    pub fn take_disk_check(&mut self) -> Option<DiskCheck> {
        self.reap_writer();
        let check = self
            .disk_checks
            .iter_mut()
            .find(|c| c.lease.strong_count() == 0)?;
        let lease = Arc::new(());
        check.lease = Arc::downgrade(&lease);
        Some(DiskCheck {
            lease,
            code: check.code,
            key: check.key,
            stop: check.stop,
            withdrawn: check.withdrawn,
        })
    }
    /// Call under the state lock after serialized disk IO. If restoration is
    /// refused, delete the record durably and then submit Removed.
    pub fn finish_disk_check(
        &mut self,
        check: &DiskCheck,
        result: DiskResult,
    ) -> Result<(), Error> {
        let i = self
            .disk_checks
            .iter()
            .position(|c| c.lease.ptr_eq(&Arc::downgrade(&check.lease)))
            .ok_or(Error::Refused)?;
        let current = &self.disk_checks[i];
        if matches!(result, DiskResult::Restored) {
            if current.withdrawn || !current.previously_paired || self.disabled {
                return Err(Error::Refused);
            }
            self.paired.insert(current.key);
        }
        self.disk_checks.remove(i);
        Ok(())
    }
    fn checking(&self, key: Key) -> bool {
        self.disk_checks.iter().any(|c| c.key == key)
    }
    fn is_original(&self, attempt: Attempt, original: &Arc<()>) -> bool {
        self.originals
            .get(&attempt)
            .is_some_and(|w| w.ptr_eq(&Arc::downgrade(original)))
    }
    pub fn tick(&mut self, now: Time) {
        self.reap_writer();
        self.originals.retain(|_, w| w.strong_count() != 0);
        self.expire_charges();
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
            if self.receipt == Receipt::Open {
                self.receipt = Receipt::Expired;
            }
        }
    }
    // Reservations count immediately. The last valid KE3 may still refund
    // its charge, but an abandoned exchange cannot keep a spent code alive.
    fn expire_charges(&mut self) {
        let spent = self.current.take_if(|c| {
            c.outstanding.retain(|slot| slot.strong_count() > 0);
            c.total == 10 && c.outstanding.is_empty()
        });
        if spent.is_some() && self.receipt == Receipt::Open {
            self.receipt = Receipt::Exhausted;
        }
    }
    pub fn create(
        &mut self,
        now: Time,
        purpose: Purpose,
        audio: bool,
    ) -> Result<(Id, &Code), Error> {
        self.tick(now);
        if self.disabled || (purpose == Purpose::LongTerm && (self.guest_open() || self.cleaning())) {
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
        self.receipt = Receipt::Open;
        let c = self.current.insert(Current {
            outstanding: Vec::new(),
            record,
            total: 0,
            outside: 0,
            used: false,
        });
        Ok((id, &c.record.code))
    }
    /// Withdraw the unused code when a session-key guest connects. A claimed grant keeps
    /// its own result and cannot restore this code on failure.
    pub fn replace_unused(&mut self) {
        self.current = None;
    }
    /// Read through the admission clock. The caller chooses whether the
    /// authenticated local channel is allowed to receive the code.
    pub fn offer(&self, now: Time) -> (Receipt, Option<(&Code, u64, bool)>) {
        let offer = self.current.as_ref().filter(|c| !c.used).map(|c| {
            let left = LIFE.saturating_sub(now.elapsed(c.record.born));
            (&c.record.code, left.div_ceil(1000), c.outside >= 5)
        });
        (self.receipt, offer)
    }
    pub fn pending_code(&self) -> Option<Id> {
        self.pending.as_ref().map(|p| p.claim.record.id)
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
        if self.passes.len() >= 256 {
            return Err(Error::Busy);
        }
        let mut pass = [0; 32];
        OsRng.fill_bytes(&mut pass);
        self.passes.insert(pass, now);
        Ok(pass)
    }
    fn is_busy(&mut self, now: Time, outside: bool) -> bool {
        let gate = &mut self.gates[usize::from(outside)];
        gate.starts
            .retain(|t| now.mono_ms.saturating_sub(*t) < MINUTE);
        gate.running.retain(|slot| slot.strong_count() > 0);
        gate.running.len() >= 3 || gate.starts.len() >= 20
    }

    fn fits(&mut self, s: &Start, number: Option<Number>) -> bool {
        match s.entry {
            Entry::Number(n) => Some(n) == number,
            Entry::Lan => !s.outside,
            Entry::Pass(pass) => self.passes.remove(&pass).is_some(),
            Entry::Checked => true,
        }
    }

    /// Over TLS a retry has to show where it comes from, before anything tells
    /// whether its attempt is known. Call it once, before `waiting_for_save`.
    pub fn check_entry(
        &mut self,
        now: Time,
        s: &mut Start,
        number: Option<Number>,
    ) -> Result<(), Error> {
        self.tick(now);
        if self.disabled {
            return Err(Error::Refused);
        }
        if self.is_busy(now, s.outside) {
            return Err(Error::Busy);
        }
        if !self.fits(s, number) {
            return Err(Error::Refused);
        }
        s.entry = Entry::Checked;
        Ok(())
    }

    /// Check immediately before begin under the same lock. A matching
    /// retry must wait without consuming a handshake or starting OPAQUE.
    pub fn waiting_for_save(&self, start: &Start) -> bool {
        start.retry && self.pending.as_ref().is_some_and(|p| p.claim.matches(start))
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
        let checking = self.checking(s.peer);
        if self.is_busy(now, s.outside) {
            return Err(Error::Busy);
        }
        let slot = Arc::new(());
        let mut retry = None;
        let record = if s.retry {
            if s.tls && !self.fits(&s, number) {
                return Err(Error::Refused);
            }
            if self.pending.as_ref().is_some_and(|p| p.claim.matches(&s)) {
                return Err(Error::WaitForSave);
            }
            // The restarted app may already be using its device key. Before
            // KE3 only the random attempt identifies the unclaimed request.
            self.originals.remove(&s.attempt);
            let k = self
                .kept
                .get_mut(&s.attempt)
                .filter(|k| k.claim.matches(&s) && k.failures < 5)
                .ok_or(Error::RetryUnknown)?;
            k.failures += 1;
            retry = k.claim.credential.clone();
            Some(k.claim.record.clone())
        } else {
            if checking
                || self.paired.contains(&s.peer)
                || self.guests.contains_key(&s.peer)
                || self.originals.contains_key(&s.attempt)
                || self.kept.contains_key(&s.attempt)
                || self.pending.as_ref().is_some_and(|p| {
                    p.claim.attempt == s.attempt
                        || p.claim.peer == s.peer
                        || p.claim.device == s.peer
                })
                || !self.fits(&s, number)
            {
                return Err(Error::Refused);
            }
            self.current
                .as_mut()
                .filter(|c| c.total < 10 && (!s.outside || c.outside < 5))
                .map(|c| {
                    c.outstanding.push(Arc::downgrade(&slot));
                    c.total += 1;
                    c.outside += u8::from(s.outside);
                    c.record.clone()
                })
        };
        let gate = &mut self.gates[usize::from(s.outside)];
        gate.running.push(Arc::downgrade(&slot));
        gate.starts.push_back(now.mono_ms);
        let original = Arc::new(());
        if !s.retry && record.is_some() {
            self.originals.insert(s.attempt, Arc::downgrade(&original));
        }
        Ok(Exchange {
            original,
            slot,
            retry,
            start: s,
            epoch: self.epoch,
            record,
        })
    }
    /// The device a kept result belongs to. Another key can ask for it.
    pub fn retry_device(&self, attempt: Attempt) -> Option<Key> {
        self.kept.get(&attempt).map(|k| k.claim.device)
    }
    /// The result of a retry that `finish` granted before, in case the Host had
    /// to wait since. It can be superseded by now. This counts nothing.
    pub fn granted(&mut self, now: Time, attempt: Attempt) -> Result<Outcome, Error> {
        self.tick(now);
        let k = self.kept.get(&attempt).ok_or(Error::RetryUnknown)?;
        Ok(Outcome::Granted {
            purpose: k.claim.record.purpose,
            token: k.token.clone(),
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
                x.start.tag.as_ref().is_some_and(|tag| a.belongs_to(tag))
                    && a.attempt == x.start.attempt
                    && x.record.as_ref().is_some_and(|r| r.purpose == a.purpose)
            })
            .map(|a| Proof {
                // Without a proven key nothing can be granted to it.
                identity: a.device().unwrap_or(x.start.peer),
                name: a.name.clone(),
                desktop_capable: !x.start.tls && !a.over_tls(),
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

        if self.disabled || x.epoch != self.epoch {
            return Err(Error::Refused);
        }
        let Some(proof) = proof else {
            drop(x.slot);
            self.expire_charges();
            return Err(Error::Refused);
        };
        let record = x.record.ok_or(Error::Refused)?;
        if s.retry {
            let k = self
                .kept
                .get_mut(&s.attempt)
                .filter(|k| k.claim.record.id == record.id && k.claim.matches(&s))
                .ok_or(Error::RetryUnknown)?;
            if s.tls && proof.identity != k.claim.device {
                return Err(Error::RetryUnknown);
            }
            k.failures -= 1;
            if proof.identity != s.peer && proof.identity != k.claim.device {
                return Err(Error::Refused);
            }
            return Ok(Outcome::Granted {
                purpose: record.purpose,
                token: k.token.clone(),
            });
        }
        if !self.is_original(s.attempt, &x.original) {
            return Err(Error::Refused);
        }
        if let Some(c) = self.current.as_mut().filter(|c| c.record.id == record.id) {
            c.total -= 1;
            c.outside -= u8::from(s.outside);
        }
        let kind = proof.admission.as_ref().map_or(Kind::Browser, |a| a.kind);
        let credential = proof.admission.map(|a| {
            Arc::new(a.keep(Code::parse(&record.code.grouped()).expect("generated code")))
        });
        self.admit(
            now,
            Verified {
                original: x.original,
                kind,
                claim: Claim {
                    credential,
                    record,
                    peer: s.peer,
                    device: proof.identity,
                    tls: s.tls,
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
        if !self.is_original(a.attempt, &v.original) {
            return Err(Error::Refused);
        }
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
        if self.checking(a.device)
            || self.checking(a.peer)
            || self.kept.contains_key(&a.attempt)
            || self.guests.contains_key(&a.device)
            || self.guests.contains_key(&a.peer)
            || self.paired.contains(&a.peer)
        {
            return Err(Error::Refused);
        }
        match a.record.purpose {
            Purpose::Temporary => {
                if !v.desktop_capable {
                    return Err(Error::DirectRequired);
                }
                if a.device != a.peer {
                    return Err(Error::Refused);
                }
                if self.guests.len() >= 4 {
                    return Err(Error::Full);
                }
                let mut token = Token(Zeroizing::new([0; 32]));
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
                let guard = SaveGuard(Arc::new(()));
                let writer = Arc::downgrade(&guard.0);
                let result = Outcome::Save {
                    guard,
                    kind: v.kind,
                    device: a.device,
                    name: v.name,
                };
                self.pending = Some(Pending {
                    writer,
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
            self.receipt = Receipt::Used(a.device);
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
    /// Check directly before committing. `saved` would only report it later,
    /// when the pairing is already on disk.
    pub fn save_withdrawn(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.withdrawn)
    }
    /// The Host stopped this pairing without voiding its code, for example by
    /// ending all connections.
    pub fn withdraw_save(&mut self) {
        if let Some(p) = &mut self.pending {
            p.withdrawn = true;
        }
    }
    pub fn saved(
        &mut self,
        now: Time,
        guard: SaveGuard,
        token: Option<Token>,
    ) -> Result<Outcome, Error> {
        self.tick(now);
        let p = self
            .pending
            .take_if(|p| p.writer.ptr_eq(&Arc::downgrade(&guard.0)))
            .ok_or(Error::Refused)?;
        let Some(token) = token else {
            return Err(Error::Refused);
        };
        let key = p.claim.device;
        // Pairing again was stopped. The device keeps its earlier one, with the
        // desktop and the answer kept for a retry.
        let stop = if p.withdrawn && self.paired.contains(&key) {
            None
        } else {
            self.pairing_changed(key, !p.withdrawn)?
        };
        if p.withdrawn {
            return Ok(Outcome::Withdraw { key, stop });
        }
        Ok(self.grant(now, p.claim, token))
    }
    pub fn revoking(&self, id: Id) -> bool {
        self.pending.as_ref().is_some_and(|p| p.claim.record.id == id && p.withdrawn)
            || self.disk_checks.iter().any(|c| c.code == id && c.withdrawn)
    }
    pub fn revoke(&mut self, id: Id) -> (Revocation, Option<Id>) {
        self.reap_writer();
        if let Some(check) = self.disk_checks.iter_mut().find(|c| c.code == id) {
            check.withdrawn = true;
            return (Revocation::CheckDisk, check.stop);
        }
        let mut status = Revocation::Done;
        if let Some(p) = self.pending.as_mut().filter(|p| p.claim.record.id == id) {
            p.withdrawn = true;
            status = Revocation::Pending;
        }
        if self.current.as_ref().is_some_and(|c| c.record.id == id) {
            self.receipt = Receipt::Withdrawn;
            self.current = None;
        }
        if let Some(key) = self
            .kept
            .values()
            .find(|k| k.claim.record.id == id && k.claim.record.purpose == Purpose::Temporary)
            .map(|k| k.claim.device)
        {
            return (status, self.end_guest(key));
        }
        (status, None)
    }
    /// The standalone input switch leaves the existing paired viewer in
    /// place. Managed access shutdown, by contrast, ends every desktop.
    pub fn pause_input(&mut self) -> Option<Id> {
        let viewer = match self.desktop {
            Desktop::Live { guest: false, .. } => Some(self.desktop),
            _ => None,
        };
        let stop = self.set_access(false);
        if let Some(viewer) = viewer {
            self.desktop = viewer;
            return None;
        }
        stop
    }

    pub fn set_access(&mut self, on: bool) -> Option<Id> {
        self.disabled = !on;
        if !on {
            self.epoch += 1;
            self.originals.clear();
            for check in &mut self.disk_checks {
                check.withdrawn = true;
            }

            self.current = None;
            self.guests.clear();
            self.passes.clear();
            self.kept
                .retain(|_, k| k.claim.record.purpose == Purpose::LongTerm);
            if let Some(p) = &mut self.pending {
                p.withdrawn = true;
            }
            return self.cancel(None);
        }
        None
    }
}

#[cfg(test)]
mod tests;
