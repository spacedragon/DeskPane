//! Use compositor-authorized data control only. Never create a surface,
//! steal keyboard focus, synthesize an input serial or request PRIMARY.
use super::{Backend, Change, Payload, Result, LIMIT, PNG_LIMIT, PNG_TIMEOUT, TIMEOUT};
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::fd::{AsFd, AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
    time::Instant,
};
use wayland_client::{
    delegate_noop, event_created_child,
    globals::{registry_queue_init, GlobalList, GlobalListContents},
    protocol::{wl_registry, wl_seat::WlSeat},
    Connection, Dispatch, EventQueue, QueueHandle,
};

const PNG: &str = "image/png";
const TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// Where a selection goes, what is left of it and when it last moved.
type Outgoing = (File, std::io::Cursor<std::sync::Arc<[u8]>>, Instant);

#[derive(Default)]
struct State {
    access: super::Access,
    stopped: bool,
    selection: u64,
    listening: bool,
    changed: bool,
    marker: String,
    mime: Option<String>,
    has_png: bool,
    image: bool,
    requested: bool,
    other: bool,
    own: bool,
    text_alternative: bool,

    skip: bool,
    deferred: Option<Deferred>,
    incoming: Option<(UnixStream, Vec<u8>, Instant)>,
    retry_after: Option<Instant>,
    outgoing: Vec<Outgoing>,
}

delegate_noop!(State: ignore WlSeat);
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Never move an active grant between seats.
        if matches!(event, wl_registry::Event::Global {interface, ..} if interface == "wl_seat") {
            state.stopped = true;
        }
    }
}

// Keep a server-side offer while paused. Its bytes are requested only
// after focus returns, and only for an offer received after the baseline.
type RequestOffer = Box<dyn Fn(Option<&UnixStream>)>;
struct Deferred(RequestOffer);
impl Drop for Deferred {
    fn drop(&mut self) {
        (self.0)(None);
    }
}

type SetSelection = Box<dyn Fn(&QueueHandle<State>, Payload)>;
struct Wayland {
    queue: EventQueue<State>,
    state: State,
    set: SetSelection,
}

pub(super) fn open(listen: bool) -> Result<Box<dyn Backend>> {
    Ok(Box::new(connect(listen)?))
}

fn connect(listen: bool) -> Result<Wayland> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let q = queue.handle();
    if globals
        .contents()
        .with_list(|list| list.iter().filter(|g| g.interface == "wl_seat").count())
        != 1
    {
        return Err("expected one seat".into());
    }
    let seat = globals.bind(&q, 1..=1, ())?;
    let mut state = State {
        marker: format!("application/x-deskpane-{}", uuid::Uuid::new_v4()),
        ..Default::default()
    };
    let set = ext::bind(&globals, &q, &seat, &state.marker, listen)
        .or_else(|| wlr::bind(&globals, &q, &seat, &state.marker, listen))
        .ok_or("data control unavailable")?;
    // Drain the initial selection without requesting its contents.
    queue.roundtrip(&mut state)?;
    if state.stopped {
        return Err("seat unavailable".into());
    }
    state.listening = listen;
    Ok(Wayland { queue, state, set })
}

impl State {
    fn offer(&mut self, mime: String) {
        self.has_png |= mime == PNG;
        self.own |= mime == self.marker;
        self.text_alternative |=
            mime.starts_with("text/") || matches!(mime.as_str(), "STRING" | "TEXT" | "UTF8_STRING");
        if mime == self.marker
            || matches!(
                mime.as_str(),
                "text/uri-list"
                    | "x-special/gnome-copied-files"
                    | "application/x-kde-cutselection"
                    | "x-kde-passwordManagerHint"
                    | "application/x-kde-passwordManagerHint"
            )
        {
            self.skip = true;
        }
        let rank = |s: &str| {
            TYPES
                .iter()
                .position(|t| t.eq_ignore_ascii_case(s))
                .unwrap_or(TYPES.len())
        };
        if rank(&mime) < self.mime.as_deref().map_or(TYPES.len(), rank) {
            self.mime = Some(mime);
        }
    }

    fn send(&mut self, fd: OwnedFd, item: &Payload) {
        if self.outgoing.len() >= 8 {
            return;
        }
        // A reader that never consumes the pipe must not stall revocation.
        // SAFETY: fd is owned and live, both operations take integer arguments.
        unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
            {
                return;
            }
        }
        self.outgoing.push((
            File::from(fd),
            std::io::Cursor::new(match item {
                Payload::Text(s) => std::sync::Arc::from(s.as_bytes()),
                Payload::Png(png) => png.clone(),
            }),
            Instant::now(),
        ));
    }

    fn request(&mut self, paused: bool) -> Result<Change> {
        if paused {
            self.incoming = None;
            self.requested = false;
        } else if let Some(offer) = self.deferred.as_ref().filter(|_| {
            (!self.image || self.requested)
                && self.incoming.is_none()
                && self.retry_after.is_none_or(|t| Instant::now() >= t)
        }) {
            self.retry_after = None;
            let (rx, tx) = UnixStream::pair()?;
            rx.set_nonblocking(true)?;
            let receive = || {
                (offer.0)(Some(&tx));
                Ok(())
            };
            if self.image {
                self.access.check()?;
                receive()?;
            } else if !self.access.request_text(receive)? {
                self.deferred = None;
                self.changed = false;
                return Ok(Change::Revoked);
            }
            self.incoming = Some((rx, Vec::new(), Instant::now()));
        }
        Ok(Change::Unchanged)
    }

    fn transfer(&mut self) -> Change {
        self.outgoing.retain_mut(|(file, bytes, start)| {
            if start.elapsed() > PNG_TIMEOUT {
                return false;
            }
            while bytes.position() < bytes.get_ref().len() as u64 {
                if !self.access.active() {
                    return false;
                }
                match file.write(&bytes.get_ref()[bytes.position() as usize..]) {
                    Ok(0) => return false,
                    Ok(n) => {
                        bytes.set_position(bytes.position() + n as u64);
                        *start = Instant::now();
                    }
                    Err(e) => return e.kind() == ErrorKind::WouldBlock,
                }
            }
            false
        });
        let Some((stream, mut bytes, start)) = self.incoming.take() else {
            return Change::Unchanged;
        };
        if !self.image && !self.access.text_allowed() {
            self.deferred = None;
            return Change::Revoked;
        }
        let limit = if self.image { PNG_LIMIT } else { LIMIT };
        if start.elapsed() <= if self.image { PNG_TIMEOUT } else { TIMEOUT } {
            if !self.access.active() {
                return Change::Unchanged;
            }
            let prev = bytes.len();
            // Read at most one byte beyond the cap. Do not wait for EOF or
            // attempt UTF-8 decoding after overflow, even across chunks.
            let result = (&stream)
                .take((limit + 1 - bytes.len()) as u64)
                .read_to_end(&mut bytes);
            if bytes.len() > limit {
                self.deferred = None;
                return if self.image {
                    Change::Unchanged
                } else {
                    Change::TooLarge(self.access.text.clone())
                };
            }
            match result {
                Ok(_) => {
                    self.deferred = None;
                    return if self.image {
                        Change::Png(bytes)
                    } else {
                        Change::Text(bytes, self.access.text.clone())
                    };
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let start = if self.image && prev < bytes.len() {
                        Instant::now()
                    } else {
                        start
                    };
                    self.incoming = Some((stream, bytes, start));
                    return if self.image {
                        Change::Unchanged
                    } else {
                        Change::Busy
                    };
                }
                Err(_) => (),
            }
        }
        // Drop this pipe and its partial bytes. The current offer can be
        // requested again, but never while paused or after replacement.
        if self.image {
            self.deferred = None;
            return Change::Unchanged;
        }
        self.retry_after = Some(Instant::now() + TIMEOUT);
        Change::Busy
    }
}

impl Backend for Wayland {
    fn bind_access(&mut self, access: super::Access) {
        self.state.access = access;
    }
    fn poll(&mut self, paused: bool) -> Result<Change> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == ErrorKind::WouldBlock => {}
                result => {
                    result?;
                }
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        let request = self.state.request(paused)?;
        self.queue.flush()?;
        if self.state.stopped {
            return Err("data control withdrawn".into());
        }
        if paused || matches!(request, Change::Revoked) {
            return Ok(request);
        }
        let changed = std::mem::take(&mut self.state.changed);
        if changed && self.state.image {
            return Ok(Change::PngOffer);
        }
        if changed && self.state.other {
            return Ok(Change::Other);
        }
        Ok(match self.state.transfer() {
            Change::Unchanged if !self.state.image && self.state.deferred.is_some() => Change::Busy,
            Change::Unchanged if changed => Change::Clear,
            change => change,
        })
    }

    fn selection(&self) -> u64 {
        self.state.selection
    }

    fn pending(&self) -> bool {
        self.state.incoming.is_some()
    }

    fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }
    fn request_png(&mut self) -> Result<()> {
        self.state.requested = self.state.image;
        Ok(())
    }
    fn publish(&mut self, text: Payload) -> Result<()> {
        self.state.incoming = None;
        self.state.deferred = None;
        self.state.retry_after = None;
        self.state.access.check()?;
        (self.set)(&self.queue.handle(), text);
        self.queue.roundtrip(&mut self.state)?;
        if self.state.stopped {
            return Err("data control withdrawn".into());
        }
        Ok(())
    }
}

// ext-data-control and its wlroots predecessor have identical selection
// semantics but distinct generated Rust types.
macro_rules! data_control {
    () => {
        delegate_noop!(State: ignore Manager);
        pub(super) fn bind(globals: &GlobalList, q: &QueueHandle<State>, seat: &WlSeat,
            marker: &str, listen: bool) -> Option<SetSelection> {
            let manager: Manager = globals.bind(q, 1..=1, ()).ok()?;
            if !listen { return Some(Box::new(|_, _| {})); }
            let device = manager.get_data_device(seat, q, ());
            let marker = marker.to_owned();
            Some(Box::new(move |q, text| {
                let png=matches!(text,Payload::Png(_));
                let source = manager.create_data_source(q, text);
                if png { source.offer(PNG.into()); } else {for t in TYPES { source.offer(t.into()); }}
                source.offer(marker.clone());
                device.set_selection(Some(&source));
            }))
        }

        impl Dispatch<Device, ()> for State {
            event_created_child!(State, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, ())]);
            fn event(state: &mut Self, _: &Device, event: device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    device::Event::DataOffer { .. } => { state.mime = None; state.skip = false; state.has_png=false;state.own=false;state.text_alternative=false; }
                    device::Event::Selection { id } => {
                        state.access.new_selection();
                        state.selection = state.selection.wrapping_add(1);
                        state.changed = state.listening;
                        state.image=false;
                        state.requested=false;
                        // An empty selection retires queued writes just like X11 owner loss.
                        state.other=state.listening && id.is_none();
                        state.retry_after = None;
                        state.incoming = None;
                        state.deferred = None;
                        if let Some(offer) = id {
                            state.other=state.listening && !state.own;
                            if state.listening && !state.skip {
                                if state.has_png && !state.text_alternative && state.mime.is_none() {
                                    state.mime=Some(PNG.into());
                                    state.image=true;
                                }
                                if let Some(mime) = state.mime.take() {
                                    state.other=false;
                                    state.deferred = Some(Deferred(Box::new(move |tx| match tx {
                                        Some(tx) => offer.receive(mime.clone(), tx.as_fd()),
                                        None => offer.destroy(),
                                    })));
                                    return;
                                }
                            }
                            offer.destroy();
                        }
                    }
                    device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
                    device::Event::Finished => state.stopped = true,
                    _ => (),
                }
            }
        }

        impl Dispatch<Offer, ()> for State {
            fn event(state: &mut Self, _: &Offer, event: offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                if let offer::Event::Offer { mime_type } = event { state.offer(mime_type); }
            }
        }

        impl Dispatch<Source, Payload> for State {
            fn event(state: &mut Self, source: &Source, event: source::Event, text: &Payload, _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    source::Event::Send {mime_type, fd} if match text {Payload::Text(_)=>TYPES.contains(&mime_type.as_str()),Payload::Png(_)=>mime_type==PNG} => state.send(fd, text),
                    source::Event::Cancelled => source.destroy(),
                    _ => (),
                }
            }
        }
    }
}

mod ext {
    use super::*;
    use wayland_protocols::ext::data_control::v1::client::{
        ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
        ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager,
        ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
        ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
    };
    data_control!();
}

mod wlr {
    use super::*;
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1::{self as device, ZwlrDataControlDeviceV1 as Device},
        zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 as Manager,
        zwlr_data_control_offer_v1::{self as offer, ZwlrDataControlOfferV1 as Offer},
        zwlr_data_control_source_v1::{self as source, ZwlrDataControlSourceV1 as Source},
    };
    data_control!();
}

#[cfg(test)]
#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_wayland_transfer_after_revoke() {
    use super::Clipboard;
    use std::time::Duration;
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let mut owner = connect(true).unwrap();
    let old = Clipboard::open().unwrap();
    let mut previous = old.subscribe();
    owner.write("before loss".into()).unwrap();
    // Accept the native transfer request, hold its FD without sending
    // any bytes, then retire the grant and start a fresh subscription.
    let deadline = Instant::now() + Duration::from_secs(2);
    while owner.state.outgoing.is_empty() {
        assert!(Instant::now() < deadline);
        owner.queue.roundtrip(&mut owner.state).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(old);
    let fresh = Clipboard::open().unwrap();
    let mut changes = fresh.subscribe();
    owner.poll(false).unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(previous.try_recv().is_err());
    assert!(changes.try_recv().is_err());
    assert_eq!(fresh.read(), None);
    owner.write("after grant".into()).unwrap();
    while changes.is_empty() {
        assert!(Instant::now() < deadline);
        owner.poll(false).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(changes.try_recv().unwrap(), "after grant");
}

#[cfg(test)]
#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
fn isolated_wayland_transfer_without_eof() {
    use super::{Clipboard, TextRead};
    use std::time::Duration;
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    let mut owner = connect(true).unwrap();
    let reader = Clipboard::open().unwrap();
    owner.write("controlled pipe".into()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while owner.state.outgoing.is_empty() {
        assert!(Instant::now() < deadline);
        owner.queue.roundtrip(&mut owner.state).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let (mut writer, _, _) = owner.state.outgoing.pop().unwrap();
    writer.write_all(&vec![b'a'; LIMIT]).unwrap();
    assert_eq!(reader.read_text(), TextRead::Busy);
    assert_eq!(reader.count(), 0);
    writer.write_all(b"b").unwrap();
    // Keep the source open. The reader must terminate the transfer on its own.
    while reader.read_text() != TextRead::TooLarge {
        assert!(Instant::now() < deadline);
    }
    let count = reader.count();
    assert!(count > 0);
    assert!(writer.write_all(b"more").is_err());
    assert_eq!(reader.read_text(), TextRead::TooLarge);
    assert_eq!(reader.count(), count);
}

#[cfg(test)]
#[test]
fn native_text_requests_and_completion_follow_the_original_selection() {
    use super::{Access, Snapshot, TextRead};
    use std::{cell::Cell, rc::Rc};
    use tokio::sync::{broadcast, watch};

    let (grant, permission) = watch::channel(());
    let (current, grants) = watch::channel(permission);
    let mut state = State {
        access: Access {
            grants: Some(grants),
            ..Default::default()
        },
        ..Default::default()
    };
    let requests = Rc::new(Cell::new(0));
    let offer = |state: &mut State| {
        state.access.new_selection();
        let requests = requests.clone();
        state.deferred = Some(Deferred(Box::new(move |tx| {
            if let Some(mut tx) = tx {
                requests.set(requests.get() + 1);
                tx.write_all(b"copy").unwrap();
            }
        })));
    };
    offer(&mut state);
    state.request(true).unwrap();
    assert_eq!(requests.get(), 0);
    state.request(false).unwrap();
    assert_eq!(requests.get(), 1);
    let late = state.transfer();
    assert!(matches!(late, Change::Text(..)));

    // Transport withdraws while the native session is still running.
    offer(&mut state);
    drop(grant);
    assert!(matches!(state.request(false).unwrap(), Change::Revoked));
    assert_eq!(requests.get(), 1);
    assert!(state.deferred.is_none());
    let (_fresh, permission) = watch::channel(());
    current.send_replace(permission);
    state.request(false).unwrap();
    assert_eq!(requests.get(), 1);

    let mut snapshot = Snapshot::default();
    let (changes, mut rx) = broadcast::channel(2);
    let (images, _) = broadcast::channel(1);
    snapshot.apply(1, late, &changes, &images);
    assert_eq!(snapshot.read_text(), TextRead::Revoked);
    assert!(rx.try_recv().is_err());
    offer(&mut state);
    state.request(false).unwrap();
    assert_eq!(requests.get(), 2);
    snapshot.apply(2, state.transfer(), &changes, &images);
    assert_eq!(rx.try_recv().unwrap(), "copy");
    // The next request has already reached the owner when permission ends.
    offer(&mut state);
    state.request(false).unwrap();
    assert_eq!(requests.get(), 3);
    drop(_fresh);
    assert_eq!(snapshot.read_text(), TextRead::Revoked);
    assert!(matches!(state.transfer(), Change::Revoked));
    assert!(state.deferred.is_none());

    state.image = true;
    offer(&mut state);
    state.request(false).unwrap();
    assert_eq!(requests.get(), 3);
    state.requested = true;
    state.request(false).unwrap();
    assert_eq!(requests.get(), 4);
    assert!(matches!(state.transfer(), Change::Png(_)));
}
