//! XFixes tracks ownership changes, including repeated copies by one window.
//! The hidden requestor uses only CLIPBOARD. PRIMARY is left alone.
use super::{Backend, Change, Result, LIMIT};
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
        CLIPBOARD, TARGETS, UTF8_STRING, DESKPANE_TEXT,
        UTF8: b"text/plain;charset=utf-8", PLAIN: b"text/plain",
        FILES: b"text/uri-list", GNOME: b"x-special/gnome-copied-files",
        SECRET: b"x-kde-passwordManagerHint",
    }
}

struct X11 {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    owned: Option<String>,
    pending: Option<(Timestamp, Atom)>,
    deferred: Option<Timestamp>,
}

pub(super) fn open(listen: bool) -> Result<Box<dyn Backend>> {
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
    Ok(Box::new(X11 {
        conn,
        window,
        atoms,
        owned: None,
        pending: None,
        deferred: None,
    }))
}

impl X11 {
    fn request(&mut self, time: Timestamp, target: Atom) -> Result<()> {
        self.pending = Some((time, target));
        self.conn.convert_selection(
            self.window,
            self.atoms.CLIPBOARD,
            target,
            self.atoms.DESKPANE_TEXT,
            time,
        )?;
        Ok(())
    }

    fn serve(&self, ev: SelectionRequestEvent) -> Result<()> {
        let a = self.atoms;
        let types = [a.TARGETS, a.UTF8_STRING, a.UTF8, a.PLAIN];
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
                &types,
            )?;
        } else if types.contains(&ev.target) {
            self.conn.change_property8(
                PropMode::REPLACE,
                ev.requestor,
                property,
                ev.target,
                self.owned.as_deref().unwrap_or_default().as_bytes(),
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
    fn poll(&mut self, paused: bool) -> Result<Change> {
        let a = self.atoms;
        let mut change = Change::Unchanged;
        if paused {
            self.pending = None;
        }
        while let Some(event) = self.conn.poll_for_event()? {
            match event {
                Event::XfixesSelectionNotify(ev) if ev.selection == a.CLIPBOARD => {
                    self.pending = None;
                    change = Change::Clear;
                    self.deferred = (ev.owner != self.window && ev.owner != NONE)
                        .then_some(ev.selection_timestamp);
                }
                Event::SelectionClear(_) => self.owned = None,
                Event::SelectionRequest(ev) => self.serve(ev)?,
                Event::SelectionNotify(ev)
                    if ev.selection == a.CLIPBOARD
                        && ev.property == a.DESKPANE_TEXT
                        && self.pending == Some((ev.time, ev.target)) =>
                {
                    self.pending = None;
                    let reply = self
                        .conn
                        .get_property(
                            true,
                            self.window,
                            ev.property,
                            AtomEnum::ANY,
                            0,
                            (LIMIT / 4) as u32,
                        )?
                        .reply()?;
                    if reply.bytes_after != 0 {
                        continue;
                    }
                    if ev.target == a.TARGETS && reply.type_ == u32::from(AtomEnum::ATOM) {
                        let types = reply.value32().into_iter().flatten().collect::<Vec<_>>();
                        if [a.FILES, a.GNOME, a.SECRET]
                            .iter()
                            .any(|t| types.contains(t))
                        {
                            continue;
                        }
                        if let Some(target) = [a.UTF8_STRING, a.UTF8, a.PLAIN]
                            .into_iter()
                            .find(|t| types.contains(t))
                        {
                            self.request(ev.time, target)?;
                        }
                    } else if reply.format == 8 && reply.type_ == ev.target {
                        change = Change::Text(reply.value);
                    }
                }
                _ => (),
            }
        }
        if !paused {
            if let Some(time) = self.deferred.take() {
                self.request(time, a.TARGETS)?;
            }
        }
        self.conn.flush()?;
        Ok(change)
    }

    fn pending(&self) -> bool {
        self.pending.is_some()
    }

    fn write(&mut self, text: String) -> Result<()> {
        self.pending = None;
        self.deferred = None;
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
