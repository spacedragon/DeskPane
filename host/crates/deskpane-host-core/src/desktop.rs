use super::*;
use subtle::ConstantTimeEq;

pub struct Guest {
    pub name: String,
    pub audio: bool,
    pub admitted: Time,
    pub(super) disconnected: Option<Time>,
    pub(super) taken: bool,
    pub(super) token: Token,
}
impl Guest {
    pub fn disconnected_since(&self) -> Option<Time> {
        self.disconnected
    }
    pub fn taken_over(&self) -> bool {
        self.taken
    }
}
#[derive(Clone, Copy, Default)]
pub(super) enum Desktop {
    #[default]
    Free,
    Live {
        id: Id,
        key: Key,
        guest: bool,
    },
    Cleaning {
        old: Id,
        since: Time,
        next: Option<(Id, Key)>,
    },
}
#[derive(Debug, PartialEq, Eq)]
pub enum Open {
    Live(Id),
    StopGuest { old: Id, reservation: Id },
    GuestBusy,
    Busy,
    TakenOver,
    Denied,
}

impl Host {
    pub fn is_paired(&self, key: Key) -> bool {
        self.paired.contains(&key)
    }
    pub fn guest(&self, key: Key) -> Option<&Guest> {
        self.guests.get(&key)
    }
    pub fn guest_open(&self) -> bool {
        matches!(self.desktop, Desktop::Live { guest: true, .. })
    }
    pub fn cleaning(&self) -> bool {
        matches!(self.desktop, Desktop::Cleaning { .. })
    }
    /// Check under the host lock before beginning an external write.
    /// Serialize approvals and saves through the same writer.
    pub fn check_pairing(&self, key: Key) -> Result<(), Error> {
        if self.checking(key) || self.guests.contains_key(&key) {
            return Err(Error::Refused);
        }
        Ok(())
    }
    /// Returns the session to stop. Only closed() releases the slot.
    pub fn pairing_changed(&mut self, key: Key, paired: bool) -> Result<Option<Id>, Error> {
        let mut stop = None;
        if paired {
            self.check_pairing(key)?;
            self.paired.insert(key);
        } else {
            if let Some(c) = self.disk_checks.iter_mut().find(|c| c.key == key) {
                c.withdrawn = true;
            }
            self.paired.remove(&key);
            self.guests.remove(&key);
            stop = self.cancel(Some(key));
        }
        self.kept.retain(|_, k| k.claim.device != key);
        if let Some(p) = self.pending.as_mut().filter(|p| p.claim.device == key) {
            p.withdrawn = true;
        }
        Ok(stop)
    }
    pub fn end_guest(&mut self, key: Key) -> Option<Id> {
        self.guests.remove(&key)?;
        self.kept.retain(|_, k| k.claim.device != key);
        self.cancel(Some(key))
    }
    pub(super) fn cancel(&mut self, key: Option<Key>) -> Option<Id> {
        match self.desktop {
            Desktop::Live { id, key: k, .. } if key.is_none_or(|v| v == k) => {
                self.desktop = Desktop::Cleaning {
                    old: id,
                    next: None,
                    since: Time::default(),
                };
                Some(id)
            }
            Desktop::Cleaning {
                old, ref mut next, ..
            } => {
                if key.is_none() || next.is_some_and(|(_, k)| Some(k) == key) {
                    *next = None;
                }
                key.is_none().then_some(old)
            }
            _ => None,
        }
    }
    /// Signal transport loss immediately, before asynchronous cleanup.
    pub fn disconnected(&mut self, now: Time, id: Id) {
        if let Desktop::Live {
            id: current,
            key,
            guest,
        } = self.desktop
        {
            if current == id {
                if guest {
                    self.guests.get_mut(&key).unwrap().disconnected = Some(now);
                }
                self.cancel(None);
            }
        }
    }
    pub fn accepts_input(&self, id: Id) -> bool {
        matches!(self.desktop,Desktop::Live{id:i,..} if i==id)
    }
    pub fn open_guest(&mut self, now: Time, key: Key, token: &[u8; 32], automatic: bool) -> Open {
        self.tick(now);
        let Some(g) = self
            .guests
            .get_mut(&key)
            .filter(|g| bool::from(g.token.0.ct_eq(token)))
        else {
            return Open::Denied;
        };
        if automatic && g.taken {
            return Open::TakenOver;
        }
        if !matches!(self.desktop, Desktop::Free) {
            return Open::Busy;
        }
        g.taken = false;
        g.disconnected = None;
        if self
            .current
            .as_ref()
            .is_some_and(|c| !c.used && c.record.purpose == Purpose::LongTerm)
        {
            self.receipt = Receipt::GuestJoined;
            self.current = None;
        }
        let id = self.id();
        self.desktop = Desktop::Live {
            id,
            key,
            guest: true,
        };
        Open::Live(id)
    }
    /// The standalone console can pause input while retaining paired viewing.
    /// No takeover or guest access is available through this path.
    pub fn open_viewer(&mut self, key: Key) -> Open {
        if !self.paired.contains(&key) {
            return Open::Denied;
        }
        if !matches!(self.desktop, Desktop::Free) {
            return Open::Busy;
        }
        let id = self.id();
        self.desktop = Desktop::Live {
            id,
            key,
            guest: false,
        };
        Open::Live(id)
    }

    /// The transport has already authenticated this paired token.
    pub fn open_paired(&mut self, now: Time, key: Key, automatic: bool, take_over: bool) -> Open {
        if self.disabled || !self.paired.contains(&key) {
            return Open::Denied;
        }
        match self.desktop {
            Desktop::Free => self.open_viewer(key),
            Desktop::Live {
                id: old,
                key: guest,
                guest: true,
            } => {
                if automatic || !take_over {
                    return Open::GuestBusy;
                }
                let reservation = self.id();
                let g = self.guests.get_mut(&guest).unwrap();
                g.taken = true;
                g.disconnected = Some(now);
                self.desktop = Desktop::Cleaning {
                    old,
                    since: now,
                    next: Some((reservation, key)),
                };
                Open::StopGuest { old, reservation }
            }
            _ => Open::Busy,
        }
    }
    /// Call at the five-second deadline even if cleanup is still blocked.
    pub fn reservation_live(&self, now: Time, id: Id) -> bool {
        matches!(self.desktop,Desktop::Cleaning{since,next:Some((i,_)),..} if id==i && now.mono_ms.saturating_sub(since.mono_ms)<=5000)
    }
    /// Called after cleanup, or when the waiting connection disappears.
    /// Returns the sole reservation allowed to start input.
    pub fn closed(&mut self, now: Time, id: Id) -> Option<Id> {
        match self.desktop {
            Desktop::Live { id: i, key, guest } if i == id => {
                self.desktop = Desktop::Free;
                if guest {
                    self.guests.get_mut(&key).unwrap().disconnected = Some(now);
                }
            }
            Desktop::Cleaning { old, next, .. } if old == id => {
                if let Some((i, key)) = next.filter(|(i, k)| {
                    self.reservation_live(now, *i) && !self.disabled && self.paired.contains(k)
                }) {
                    self.desktop = Desktop::Live {
                        id: i,
                        key,
                        guest: false,
                    };
                    return Some(i);
                }
                self.desktop = Desktop::Free;
            }
            Desktop::Cleaning { ref mut next, .. } if next.is_some_and(|(i, _)| i == id) => {
                *next = None
            }
            _ => (),
        }
        None
    }
    /// A suspend notification is distinct from a wall-clock adjustment.
    pub fn resumed(&mut self, last_tick: Time, now: Time) -> Option<Id> {
        if let Desktop::Live { id, .. } = self.desktop {
            self.disconnected(last_tick, id);
        }
        // A heartbeat can run before the wake observer. Count sleep from
        // the last tick, but never backdate a gap past admission or extend
        // an older gap. Wall time breaks ties when the monotonic clock stops.
        let stamp = |t: &Time| (t.mono_ms, t.unix_ms);
        for guest in self.guests.values_mut() {
            if guest
                .disconnected
                .as_ref()
                .is_some_and(|gap| stamp(gap) >= stamp(&last_tick))
            {
                guest.disconnected = Some(std::cmp::max_by_key(last_tick, guest.admitted, stamp));
            }
        }
        let stop = self.cancel(None);
        self.tick(now);
        stop
    }
}
