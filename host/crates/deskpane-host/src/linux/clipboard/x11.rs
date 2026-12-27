//! XFixes tracks ownership changes, including repeated copies by one window.
//! The hidden requestor uses only CLIPBOARD. PRIMARY is left alone.
use super::{Backend, Change, Payload, Result, LIMIT, PNG_LIMIT, PNG_TIMEOUT, TIMEOUT};
use std::time::Instant;
use x11rb::{
    connection::Connection,
    protocol::{
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::*,
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    CURRENT_TIME, NONE,
};

x11rb::atom_manager! {
    Atoms: Cookies {
        CLIPBOARD, TARGETS, UTF8_STRING, DESKPANE_TEXT, INCR,
        UTF8: b"text/plain;charset=utf-8", PLAIN: b"text/plain",
        FILES: b"text/uri-list", GNOME: b"x-special/gnome-copied-files",
        SECRET: b"x-kde-passwordManagerHint", SECRET_MIME: b"application/x-kde-passwordManagerHint",
        CUT: b"application/x-kde-cutselection", PNG: b"image/png", TEXT, STRING, HTML: b"text/html",
    }
}

// Each selection and retry gets a distinct requestor. Late replies can
// never populate the property of a newer transfer (timestamps may repeat).
struct Transfer {
    window: Window,
    time: Timestamp,
    target: Atom,
    started: Instant,
    chunks: Option<Vec<u8>>,
}

struct Outgoing {
    window: Window,
    property: Atom,
    bytes: std::sync::Arc<[u8]>,
    offset: usize,
    last: Instant,
}

const CHUNK: usize = 128 * 1024;

struct X11 {
    access: super::Access,
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    owned: Option<Payload>,
    outgoing: Vec<Outgoing>,
    png_offer: Option<Timestamp>,
    selection: u64,
    pending: Option<Transfer>,
    retry_after: Option<Instant>,
    deferred: Option<Timestamp>,
}

pub(super) fn open(listen: bool) -> Result<Box<dyn Backend>> {
    Ok(Box::new(connect(listen)?))
}

fn connect(listen: bool) -> Result<X11> {
    let (conn, screen) = x11rb::connect(None)?;
    let version = conn.xfixes_query_version(5, 0)?.reply()?;
    if version.major_version < 1 {
        return Err("XFixes unavailable".into());
    }
    let atoms = Atoms::new(&conn)?.reply()?;
    let window = conn.generate_id()?;
    if listen {
        conn.create_window(
            0,
            window,
            conn.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &Default::default(),
        )?
        .check()?;
        conn.xfixes_select_selection_input(
            window,
            atoms.CLIPBOARD,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_CLIENT_CLOSE
                | SelectionEventMask::SELECTION_WINDOW_DESTROY,
        )?
        .check()?;
    }
    Ok(X11 {
        access: Default::default(),
        conn,
        window,
        atoms,
        owned: None,
        outgoing: Vec::new(),
        png_offer: None,
        selection: 0,
        pending: None,
        retry_after: None,
        deferred: None,
    })
}

impl X11 {
    fn start(&mut self, time: Timestamp, target: Atom) -> Result<()> {
        let window = self.conn.generate_id()?;
        self.conn.create_window(
            0,
            window,
            self.window,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        self.pending = Some(Transfer {
            window,
            time,
            target,
            started: Instant::now(),
            chunks: None,
        });
        self.access.check()?;
        self.conn.convert_selection(
            window,
            self.atoms.CLIPBOARD,
            target,
            self.atoms.DESKPANE_TEXT,
            time,
        )?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(transfer) = self.pending.take() {
            self.conn.destroy_window(transfer.window)?;
        }
        self.retry_after = None;
        Ok(())
    }

    fn retry(&mut self) -> Result<Change> {
        if let Some(p) = &self.pending {
            if p.target == self.atoms.PNG {
                self.finish()?;
                return Ok(Change::Unchanged);
            }
            if p.target != self.atoms.TARGETS && !self.access.text_allowed() {
                self.finish()?;
                return Ok(Change::Revoked);
            }
        }
        self.deferred = self.pending.as_ref().map(|p| p.time);
        self.finish()?;
        self.retry_after = Some(Instant::now() + TIMEOUT);
        Ok(Change::Busy)
    }

    fn receive(&mut self) -> Result<Change> {
        let a = self.atoms;
        let p = self.pending.as_mut().unwrap();
        let used = p.chunks.as_ref().map_or(0, Vec::len);
        let image = p.target == a.PNG;
        if !image && p.target != a.TARGETS && !self.access.text_allowed() {
            self.finish()?;
            return Ok(Change::Revoked);
        }
        let limit = if image { PNG_LIMIT } else { LIMIT };
        // Deletion acknowledges an INCR chunk. Never request more than
        // the remaining budget rounded up to the X11 four-byte unit.
        let reply = self
            .conn
            .get_property(
                true,
                p.window,
                a.DESKPANE_TEXT,
                AtomEnum::ANY,
                0,
                (limit - used).div_ceil(4) as u32,
            )?
            .reply()?;
        if p.target == a.TARGETS {
            if reply.bytes_after != 0
                || reply.type_ != u32::from(AtomEnum::ATOM)
                || reply.format != 32
            {
                return self.retry();
            }
            let types = reply.value32().into_iter().flatten().collect::<Vec<_>>();
            let excluded = [a.FILES, a.GNOME, a.SECRET, a.SECRET_MIME, a.CUT]
                .iter()
                .any(|t| types.contains(t));
            if let Some(target) = [a.UTF8_STRING, a.UTF8, a.PLAIN]
                .into_iter()
                .find(|t| !excluded && types.contains(t))
            {
                p.target = target;
                if !self.access.request_text(|| {
                    self.conn.convert_selection(
                        p.window,
                        a.CLIPBOARD,
                        target,
                        a.DESKPANE_TEXT,
                        p.time,
                    )?;
                    Ok(())
                })? {
                    self.finish()?;
                    return Ok(Change::Revoked);
                }
                return Ok(Change::Busy);
            }
            let png = !excluded
                && types.contains(&a.PNG)
                && ![a.TEXT, a.STRING, a.HTML].iter().any(|t| types.contains(t));
            if png {
                self.png_offer = Some(p.time);
            }
            self.finish()?;
            return Ok(if png { Change::PngOffer } else { Change::Other });
        }
        if reply.type_ == a.INCR && p.chunks.is_none() {
            let Some(lower_bound) = reply.value32().and_then(|mut sizes| sizes.next()) else {
                return self.retry();
            };
            if lower_bound as usize > limit {
                self.finish()?;
                return Ok(if image {
                    Change::Unchanged
                } else {
                    Change::TooLarge(self.access.text.clone())
                });
            }
            p.chunks = Some(Vec::new());
            return Ok(if image {
                Change::Unchanged
            } else {
                Change::Busy
            });
        }
        if reply.format != 8 || reply.type_ != p.target {
            return self.retry();
        }
        if reply.bytes_after != 0 || used + reply.value.len() > limit {
            self.finish()?;
            return Ok(if image {
                Change::Unchanged
            } else {
                Change::TooLarge(self.access.text.clone())
            });
        }
        let text = match &mut p.chunks {
            Some(chunks) if !reply.value.is_empty() => {
                chunks.extend(reply.value);
                if image {
                    p.started = Instant::now();
                    return Ok(Change::Unchanged);
                }
                return Ok(Change::Busy);
            }
            Some(chunks) => std::mem::take(chunks),
            None => reply.value,
        };
        self.finish()?;
        Ok(if image {
            Change::Png(text)
        } else {
            Change::Text(text, self.access.text.clone())
        })
    }

    fn send_chunk(&mut self, ev: PropertyNotifyEvent) -> Result<()> {
        if let Some(i) = self
            .outgoing
            .iter()
            .position(|o| o.window == ev.window && o.property == ev.atom)
        {
            let o = &mut self.outgoing[i];
            let end = (o.offset + CHUNK).min(o.bytes.len());
            self.conn.change_property8(
                PropMode::REPLACE,
                o.window,
                o.property,
                self.atoms.PNG,
                &o.bytes[o.offset..end],
            )?;
            if end == o.offset {
                self.outgoing.swap_remove(i);
            } else {
                o.offset = end;
                o.last = Instant::now();
            }
        }
        Ok(())
    }

    fn serve(&mut self, ev: SelectionRequestEvent) -> Result<()> {
        let a = self.atoms;
        let types: &[Atom] = if matches!(self.owned, Some(Payload::Png(_))) {
            &[a.TARGETS, a.PNG]
        } else {
            &[a.TARGETS, a.UTF8_STRING, a.UTF8, a.PLAIN]
        };
        let mut property = if ev.property == NONE {
            ev.target
        } else {
            ev.property
        };
        if ev.selection != a.CLIPBOARD || self.owned.is_none() {
            property = NONE;
        } else if ev.target == a.TARGETS {
            self.conn.change_property32(
                PropMode::REPLACE,
                ev.requestor,
                property,
                AtomEnum::ATOM,
                types,
            )?;
        } else if ev.target == a.PNG
            && matches!(&self.owned,Some(Payload::Png(bytes)) if bytes.len()>CHUNK)
        {
            let Some(Payload::Png(bytes)) = &self.owned else {
                unreachable!()
            };
            if self.outgoing.len() >= 8
                || self
                    .outgoing
                    .iter()
                    .any(|o| o.window == ev.requestor && o.property == property)
            {
                property = NONE;
            } else {
                self.conn.change_window_attributes(
                    ev.requestor,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )?;
                self.conn.change_property32(
                    PropMode::REPLACE,
                    ev.requestor,
                    property,
                    a.INCR,
                    &[bytes.len() as u32],
                )?;
                self.outgoing.push(Outgoing {
                    window: ev.requestor,
                    property,
                    bytes: bytes.clone(),
                    offset: 0,
                    last: Instant::now(),
                });
            }
        } else if let Some(owned) = self.owned.as_ref().filter(|_| types.contains(&ev.target)) {
            self.conn.change_property8(
                PropMode::REPLACE,
                ev.requestor,
                property,
                ev.target,
                owned.bytes(),
            )?;
        } else {
            property = NONE;
        }
        self.conn.send_event(
            false,
            ev.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: ev.time,
                requestor: ev.requestor,
                selection: ev.selection,
                target: ev.target,
                property,
            },
        )?;
        Ok(())
    }
}

impl Backend for X11 {
    fn bind_access(&mut self, access: super::Access) {
        self.access = access;
    }
    fn poll(&mut self, paused: bool) -> Result<Change> {
        let a = self.atoms;
        self.outgoing.retain(|o| o.last.elapsed() < PNG_TIMEOUT);
        let mut change = Change::Unchanged;
        if paused && self.pending.is_some() {
            self.deferred = self
                .pending
                .as_ref()
                .filter(|p| p.target != a.PNG)
                .map(|p| p.time);
            self.finish()?;
        }
        if self.pending.as_ref().is_some_and(|p| {
            p.started.elapsed()
                > if p.target == a.PNG {
                    PNG_TIMEOUT
                } else {
                    TIMEOUT
                }
        }) {
            change = self.retry()?;
        }
        while let Some(event) = self.conn.poll_for_event()? {
            self.access.check()?;
            match event {
                Event::XfixesSelectionNotify(ev) if ev.selection == a.CLIPBOARD => {
                    self.access.new_selection();
                    self.selection = self.selection.wrapping_add(1);
                    self.png_offer = None;
                    self.outgoing.clear();
                    self.finish()?;
                    change = if ev.owner == NONE {
                        Change::Other
                    } else {
                        Change::Clear
                    };
                    self.deferred = (ev.owner != self.window && ev.owner != NONE)
                        .then_some(ev.selection_timestamp);
                }
                Event::PropertyNotify(ev) if ev.state == Property::DELETE => self.send_chunk(ev)?,
                Event::SelectionClear(_) => self.owned = None,
                Event::SelectionRequest(ev) => self.serve(ev)?,
                Event::SelectionNotify(ev)
                    if ev.selection == a.CLIPBOARD
                        && self.pending.as_ref().is_some_and(|p| {
                            p.window == ev.requestor
                                && p.target == ev.target
                                && p.time == ev.time
                                && p.chunks.is_none()
                        }) =>
                {
                    change = if ev.property == a.DESKPANE_TEXT {
                        self.receive()?
                    } else {
                        self.retry()?
                    };
                }
                Event::PropertyNotify(ev)
                    if ev.atom == a.DESKPANE_TEXT
                        && ev.state == Property::NEW_VALUE
                        && self
                            .pending
                            .as_ref()
                            .is_some_and(|p| p.window == ev.window && p.chunks.is_some()) =>
                {
                    change = self.receive()?;
                }
                _ => (),
            }
        }
        if !paused && self.deferred.is_some() {
            change = Change::Busy;
            if self.retry_after.is_none_or(|t| Instant::now() >= t) {
                let time = self.deferred.take().unwrap();
                self.start(time, a.TARGETS)?;
            }
        }
        self.conn.flush()?;
        Ok(change)
    }

    fn selection(&self) -> u64 {
        self.selection
    }

    fn pending(&self) -> bool {
        self.pending.is_some()
    }

    fn sync(&mut self) -> Result<()> {
        self.conn
            .get_selection_owner(self.atoms.CLIPBOARD)?
            .reply()?;
        Ok(())
    }
    fn request_png(&mut self) -> Result<()> {
        if let Some(time) = self.png_offer.take() {
            self.start(time, self.atoms.PNG)?;
            self.conn.flush()?;
        }
        Ok(())
    }
    fn publish(&mut self, text: Payload) -> Result<()> {
        self.png_offer = None;
        self.outgoing.clear();
        self.finish()?;
        self.deferred = None;
        self.access.check()?;
        self.conn
            .set_selection_owner(self.window, self.atoms.CLIPBOARD, CURRENT_TIME)?;
        if self
            .conn
            .get_selection_owner(self.atoms.CLIPBOARD)?
            .reply()?
            .owner
            != self.window
        {
            return Err("could not own CLIPBOARD".into());
        }
        self.owned = Some(text);
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/incremental.rs"]
mod incremental;

#[cfg(test)]
#[test]
fn targets_reply_cannot_convert_text_under_a_replacement_grant() {
    use tokio::sync::watch;

    let (old, permission) = watch::channel(());
    let (current, grants) = watch::channel(permission);
    let mut access = super::Access {
        grants: Some(grants),
        ..Default::default()
    };
    let conversions = std::cell::Cell::new(0);
    let convert = || {
        conversions.set(conversions.get() + 1);
        Ok(())
    };
    access.new_selection();
    drop(old);
    let (_fresh, permission) = watch::channel(());
    current.send_replace(permission);
    assert!(!access.request_text(convert).unwrap());
    assert_eq!(conversions.get(), 0);
    access.new_selection();
    assert!(access.request_text(convert).unwrap());
    assert_eq!(conversions.get(), 1);
}
