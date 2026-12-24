//! Use compositor-authorized data control only. Never create a surface,
//! steal keyboard focus, synthesize an input serial or request PRIMARY.
use super::{Backend, Change, Result, LIMIT, TIMEOUT};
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

const TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

#[derive(Default)]
struct State {
    stopped: bool,
    listening: bool,
    changed: bool,
    marker: String,
    mime: Option<String>,
    skip: bool,
    deferred: Option<Deferred>,
    incoming: Option<(UnixStream, Vec<u8>, Instant)>,
    outgoing: Vec<(File, Vec<u8>, Instant)>,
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

type SetSelection = Box<dyn Fn(&QueueHandle<State>, String)>;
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

    fn send(&mut self, fd: OwnedFd, text: &str) {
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
        self.outgoing
            .push((File::from(fd), text.as_bytes().to_vec(), Instant::now()));
    }

    fn transfer(&mut self) -> Option<Vec<u8>> {
        self.outgoing.retain_mut(|(file, bytes, start)| {
            if start.elapsed() > TIMEOUT {
                return false;
            }
            match file.write(bytes) {
                Ok(n) => {
                    bytes.drain(..n);
                    !bytes.is_empty()
                }
                Err(e) => e.kind() == ErrorKind::WouldBlock,
            }
        });
        let (stream, mut bytes, start) = self.incoming.take()?;
        if start.elapsed() > TIMEOUT {
            return None;
        }
        match (&stream)
            .take((LIMIT + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)
        {
            Ok(_) if bytes.len() <= LIMIT => Some(bytes),
            Err(e) if e.kind() == ErrorKind::WouldBlock && bytes.len() <= LIMIT => {
                self.incoming = Some((stream, bytes, start));
                None
            }
            _ => None,
        }
    }
}

impl Backend for Wayland {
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
        if paused {
            self.state.incoming = None;
        } else if let Some(offer) = self.state.deferred.take() {
            let (rx, tx) = UnixStream::pair()?;
            rx.set_nonblocking(true)?;
            (offer.0)(Some(&tx));
            self.state.incoming = Some((rx, Vec::new(), Instant::now()));
        }
        self.queue.flush()?;
        if self.state.stopped {
            return Err("data control withdrawn".into());
        }
        let changed = std::mem::take(&mut self.state.changed);
        Ok(match self.state.transfer() {
            Some(bytes) => Change::Text(bytes),
            None if changed => Change::Clear,
            None => Change::Unchanged,
        })
    }

    fn pending(&self) -> bool {
        self.state.incoming.is_some()
    }

    fn write(&mut self, text: String) -> Result<()> {
        self.state.incoming = None;
        self.state.deferred = None;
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
                let source = manager.create_data_source(q, text);
                for t in TYPES { source.offer(t.into()); }
                source.offer(marker.clone());
                device.set_selection(Some(&source));
            }))
        }

        impl Dispatch<Device, ()> for State {
            event_created_child!(State, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, ())]);
            fn event(state: &mut Self, _: &Device, event: device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    device::Event::DataOffer { .. } => { state.mime = None; state.skip = false; }
                    device::Event::Selection { id } => {
                        state.changed = true;
                        state.incoming = None;
                        state.deferred = None;
                        if let Some(offer) = id {
                            if state.listening && !state.skip {
                                if let Some(mime) = state.mime.take() {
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

        impl Dispatch<Source, String> for State {
            fn event(state: &mut Self, source: &Source, event: source::Event, text: &String, _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    source::Event::Send {mime_type, fd} if TYPES.contains(&mime_type.as_str()) => state.send(fd, text),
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
fn isolated_delayed_offer() {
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
