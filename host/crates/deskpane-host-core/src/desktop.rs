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
        guest: Key,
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
    pub fn guest(&self, key: Key) -> Option<&Guest> {
        self.guests.get(&key)
    }
    pub fn guest_open(&self) -> bool {
        matches!(
            self.desktop,
            Desktop::Live { guest: true, .. } | Desktop::Cleaning { .. }
        )
    }
    /// Seed from disk, and call on every approval, token replacement or removal.
    /// Serialize external writes with Save. Reject guest keys before approval.
    pub fn pairing_changed(&mut self, key: Key, paired: bool) {
        if paired {
            if self.guests.contains_key(&key) {
                return;
            }
            self.paired.insert(key);
        } else {
            self.paired.remove(&key);
            self.cancel(key);
        }
        self.kept.retain(|_, k| k.claim.device != key);
        if let Some(p) = self.pending.as_mut().filter(|p| p.claim.device == key) {
            p.withdrawn = true;
        }
    }
    pub fn end_guest(&mut self, key: Key) {
        if self.guests.remove(&key).is_some() {
            self.kept.retain(|_, k| k.claim.device != key);
            self.cancel(key);
        }
    }
    fn cancel(&mut self, key: Key) {
        match &mut self.desktop {
            Desktop::Live { key: k, .. } if *k == key => self.desktop = Desktop::Free,
            Desktop::Cleaning { next, .. } if next.is_some_and(|(_, k)| k == key) => *next = None,
            _ => (),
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
    /// The transport has already authenticated this paired token.
    pub fn open_paired(&mut self, now: Time, key: Key, automatic: bool, take_over: bool) -> Open {
        if self.disabled || !self.paired.contains(&key) {
            return Open::Denied;
        }
        match self.desktop {
            Desktop::Free => {
                let id = self.id();
                self.desktop = Desktop::Live {
                    id,
                    key,
                    guest: false,
                };
                Open::Live(id)
            }
            Desktop::Live {
                id: old,
                key: guest,
                guest: true,
            } => {
                if automatic || !take_over {
                    return Open::GuestBusy;
                }
                let reservation = self.id();
                self.guests.get_mut(&guest).unwrap().taken = true;
                self.desktop = Desktop::Cleaning {
                    old,
                    guest,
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
            Desktop::Cleaning {
                old, guest, next, ..
            } if old == id => {
                if let Some(g) = self.guests.get_mut(&guest) {
                    g.disconnected = Some(now);
                }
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
    pub fn resumed(&mut self, last_tick: Time, now: Time) {
        match self.desktop {
            Desktop::Live { id, .. } => {
                self.closed(last_tick, id);
            }
            Desktop::Cleaning { guest, .. } => {
                self.desktop = Desktop::Free;
                if let Some(g) = self.guests.get_mut(&guest) {
                    g.disconnected = Some(last_tick);
                }
            }
            Desktop::Free => (),
        }
        self.tick(now);
    }
}
