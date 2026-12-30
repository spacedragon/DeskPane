//! Real AppController polls and real QUIC on two private displays.
//! The clipboard and the send path are never replaced by a fake.
use super::*;
use crate::bridge::ClipboardAccess;
use crate::transport::{self, HostClientEvent as Event, IrohTransport, client::shared_runtime};
use core::prelude::v1::test;
use deskpane_host::linux::clipboard::Clipboard;
use std::thread::sleep;

#[path = "../../../../tests/linux_clipboard/host.rs"]
mod host;
#[path = "../../../../tests/linux_clipboard/observed.rs"]
mod observed;
mod renewal;
use host::Host;
use observed::{Observed, Updates};

struct Link {
    app: TestAppContext,
    controller: Entity<AppController>,
    events: Receiver<Event>,
    owner: Clipboard,
    updates: Updates,
    host: Host,
    record: PairedHostRecord,
    transport: Arc<IrohTransport>,
}

impl Link {
    fn start() -> Self {
        let (host, record, transport) = Self::pair();
        Self::connect(host, record, transport, false)
    }

    fn pair() -> (Host, PairedHostRecord, Arc<IrohTransport>) {
        let mut host = Host::start();
        let transport = Arc::new(IrohTransport::new(
            crate::platform::profile_dir().join("test.key"),
        ));
        use crate::transport::code::{Codes, Plan, Request, Way};
        let codes = Codes::new(
            (*transport).clone(),
            Arc::new(crate::transport::directory::Directory::new("off")),
            Arc::new(crate::model::pending::PendingStore::new(crate::platform::profile_dir().join("test-pending.json"))),
        );
        let ticket = host.read();
        let code = host.read();
        let port = host.read().parse().unwrap();
        let mut record = shared_runtime().block_on(codes.run(Request {
            plan: Plan::New(Way::Address { host: "127.0.0.1".into(), port }),
            code: zeroize::Zeroizing::new(code), name: "fixture".into(),
        })).unwrap().record;
        assert_eq!(record.cert_fingerprint, deskpane_iroh::parse_ticket(ticket.strip_prefix("iroh:").unwrap()).unwrap().id.to_string());
        record.address = host.command("paired");
        record.clipboard_enabled = true;
        (host, record, transport)
    }

    fn reconnect_blocked(self) -> Self {
        self.reconnect(true)
    }

    fn reconnect(mut self, blocked: bool) -> Self {
        self.controller
            .update(&mut self.app, |ctrl, _| ctrl.disconnect_host());
        assert!(!self.authorized());
        assert!(self.updates.take().is_empty());
        self.record.address = self.host.command("disconnect");
        let Self {
            host,
            record,
            transport,
            owner,
            controller,
            app,
            ..
        } = self;
        drop((owner, controller, app));
        Self::connect(host, record, transport, blocked)
    }

    fn connect(
        mut host: Host,
        record: PairedHostRecord,
        transport: Arc<IrohTransport>,
        blocked: bool,
    ) -> Self {
        let updates = Updates::default();
        let (client, events) =
            HostSessionClient::new(Arc::new(Observed(transport.clone(), updates.clone())));
        client.set_local_clipboard(NativeBridge::clipboard_supported());
        let images = std::env::var_os("DESKPANE_TEST_TEXT_ONLY").is_none();
        client.set_local_images(images && NativeBridge::clipboard_image_supported());
        client.connect(record.clone(), "fixture".into(), "fixture".into());
        let connected = shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    match events.recv().await.unwrap() {
                        ev @ Event::Connected {
                            transport: TransportKind::Iroh,
                            ..
                        } => break ev,
                        Event::Connecting { .. } => (),
                        _ => panic!("expected QUIC connection"),
                    }
                }
            })
            .await
            .unwrap()
        });
        let Event::Connected { welcome, .. } = &connected else {
            unreachable!()
        };
        assert!(welcome.control_enabled && welcome.capabilities.clipboard_text);
        assert_eq!(*updates.image_advertised.lock().unwrap(), Some(images));
        assert_eq!(welcome.capabilities.clipboard_image, images);
        println!("CHECK hello_image={images} welcome_image={images}");
        assert_eq!(welcome.clipboard_enabled, !blocked);
        assert_eq!(welcome.capabilities.clipboard_policy.unwrap() == 0, blocked);
        client.send(WireMessage::v1(MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 0,
            target: CaptureTarget::Display {
                display_id: welcome.displays[0].id.clone(),
            },
            codec_prefs: vec![VideoCodec::H264],
            max_width: 320,
            max_height: 200,
            scale_factor: 1.,
            max_fps: 20,
            cursor_mode: Default::default(),
        })));
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let controller = app.new(|cx| AppController::new(None, None, cx));
        controller.update(&mut app, |ctrl, cx| {
            // Only display readiness and window state are synthetic. Run
            // production Welcome handling including preference restoration.
            ctrl.host_client = Arc::new(client);
            ctrl.lifecycle.session_open = true;
            ctrl.lifecycle.desired_control_state = ControlState::Controlling;
            ctrl.media_host_id = Some(record.host_id.clone());
            ctrl.store_data.hosts.push(record.clone());
            ctrl.video_router.source_override = Some("test".into());
            ctrl.input_controller.set_window_focused(true);
            ctrl.input_controller.set_video_signal_active(true);
            ctrl.handle_host_event(connected, cx);
            ctrl.sync_native_control_hooks();
            assert!(ctrl.desktop_access.clipboard && ctrl.input_controller.has_control());
            assert!(ctrl.clipboard_controller.enabled);
        });
        host.check(if blocked { "blocked" } else { "active" });
        Self {
            app,
            controller,
            events,
            updates,
            host,
            record,
            transport,
            owner: Clipboard::open().unwrap(),
        }
    }

    fn authorized(&self) -> bool {
        self.controller.read_with(&self.app, |ctrl, _| {
            ctrl.input_controller.has_control()
                && ctrl.clipboard_controller.enabled
                && ctrl.access.lease.permitted()
                && ctrl
                    .access
                    .grant
                    .as_ref()
                    .is_some_and(|grant| grant.is_live())
        })
    }

    fn tick(&mut self) {
        self.controller
            .update(&mut self.app, |ctrl, _| ctrl.on_periodic_tick(1));
    }

    // Pass each ACK and control notification to the production handler.
    // Video rendering and telemetry are outside this test.
    fn next(&mut self, accept: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(7);
        loop {
            let event = shared_runtime().block_on(async {
                tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    self.events.recv(),
                )
                .await
                .expect("event deadline")
                .unwrap()
            });
            let matched = accept(&event);
            match &event {
                Event::ClipboardAck(..)
                | Event::ControlStateChanged(_, _, _)
                | Event::ClipboardUpdate(..)
                | Event::ClipboardPolicyChanged(_)
                | Event::FileClipboardState(..)
                | Event::Disconnected { .. }
                | Event::HostError { .. } => {
                    assert!(matched, "unexpected clipboard, control or connection event");
                }
                _ => (),
            }
            if matched {
                return event;
            }
        }
    }

    fn dispatch(&mut self, event: Event) {
        self.controller
            .update(&mut self.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
    }

    // Take what arrived while the Host changed its permissions. As in the
    // application, the controller learns of the new permission from these.
    fn settle(&mut self, check: impl Fn(&Event)) {
        sleep(Duration::from_millis(200));
        while let Ok(event) = self.events.try_recv() {
            check(&event);
            if matches!(
                event,
                Event::ClipboardPolicyChanged(_)
                    | Event::ClipboardImageAck(..)
                    | Event::ClipboardImageFailed(..)
                    | Event::FileClipboardState(..)
            ) {
                self.dispatch(event);
            }
        }
    }

    fn receive(&mut self, accept: impl Fn(&Event) -> bool) -> Event {
        let event = self.next(accept);
        self.dispatch(event.clone());
        event
    }

    // Use exactly the decision made before forwarding a paste. Stop before
    // constructing any input messages or touching an input device.
    fn paste_decision(&mut self) -> Paste {
        self.controller.update(&mut self.app, |ctrl, _| {
            let held = ctrl.hold_clipboard().unwrap();
            ctrl.send_local_copy(&held);
            ctrl.clipboard_controller
                .paste
                .paste(ctrl.access.lease.generation())
        })
    }

    fn focus(&mut self, focused: bool) -> u64 {
        self.controller.update(&mut self.app, |ctrl, _| {
            ctrl.input_controller.set_window_focused(focused);
            ctrl.sync_clipboard_access();
            assert!(ctrl.access.lease.permitted());
            ctrl.access.lease.generation()
        })
    }

    fn copy(&mut self) -> String {
        let marker = self.updates.marker();
        assert!(self.owner.write(&marker));
        sleep(Duration::from_millis(200));
        self.tick();
        marker
    }

    fn delivered(&mut self, phase: &str, marker: &str, applied: bool) {
        let Event::ClipboardAck(_, ack) = self.receive(|e| matches!(e, Event::ClipboardAck(..)))
        else {
            unreachable!()
        };
        let written = self.updates.take();
        assert!(written.len() == 1 && written[0] == ack.update_id);
        assert_eq!(ack.applied, applied);
        if applied {
            self.host.check(&format!("expect {marker}"));
        } else {
            assert!(ack.reason.as_deref() == Some("clipboard_sync_disabled"));
            self.host.check("quiet");
        }
        assert!(self.authorized());
        println!(
            "CHECK {phase} control=1 live_grant=1 writes=1 marker_match=1 ack_match=1 applied={} native={} ack_class={}",
            u8::from(applied),
            u8::from(applied),
            if applied { "accepted" } else { "disabled" }
        );
    }

    fn quiet(&mut self, phase: &str, enabled: bool) {
        for _ in 0..3 {
            sleep(Duration::from_millis(200));
            self.tick();
        }
        self.host.check("quiet");
        assert_eq!(self.authorized(), enabled);
        self.controller.read_with(&self.app, |ctrl, _| {
            assert_eq!(
                ctrl.access
                    .grant
                    .as_ref()
                    .is_some_and(|grant| grant.is_live()),
                enabled
            );
            assert_eq!(ctrl.access.lease.permitted(), enabled);
        });
        assert!(self.updates.take().is_empty());
        println!(
            "CHECK {phase} live_grant={} writes=0 native=0",
            u8::from(enabled)
        );
    }
    fn policy(&mut self, active: bool) {
        self.receive(|e| matches!(e, Event::ClipboardPolicyChanged(_)));
        self.controller.read_with(&self.app, |ctrl, _| {
            assert!(ctrl.input_controller.has_control());
            assert!(ctrl.clipboard_controller.enabled);
        });
        assert_eq!(self.authorized(), active);
    }
}

fn assert_session_off() {
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::None);
    assert_eq!(NativeBridge::clipboard_pending(), None);
    assert_eq!(NativeBridge::clipboard_change_count(), 0);
    assert!(!NativeBridge::clipboard_write_string("blocked"));
    assert_eq!(
        NativeBridge::clipboard_image_supported(),
        NativeBridge::clipboard_supported()
    );
    assert!(matches!(NativeBridge::clipboard_read_image(), Ok(None)));
    assert!(NativeBridge::clipboard_read_file_paths().is_none());
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --access-checks"]
fn isolated_unavailable() {
    assert!(deskpane_iroh::loopback_only());
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(std::env::var_os("DESKPANE_PROFILE_DIR").is_some());
    if std::env::var_os("DISPLAY").is_some() {
        assert_eq!(
            std::env::var("WAYLAND_DISPLAY").as_deref(),
            Ok("wayland-denied")
        );
    } else {
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    }
    assert_session_off();
    assert!(!NativeBridge::clipboard_supported());
    for access in [ClipboardAccess::Paused, ClipboardAccess::Active] {
        NativeBridge::clipboard_set_access(access);
        assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::Busy);
        assert_eq!(NativeBridge::clipboard_pending(), Some(i64::MIN));
        assert_eq!(NativeBridge::clipboard_change_count(), 0);
        assert!(!NativeBridge::clipboard_write_string("unavailable"));
        assert!(NativeBridge::clipboard_read_image().is_err());
        assert!(NativeBridge::clipboard_write_image(sample_png(), 0).is_none());
    }
    NativeBridge::clipboard_set_access(ClipboardAccess::Off);
    assert_session_off();
    let (mut host, record, transport) = Link::pair();
    let updates = Updates::default();
    let (client, events) = HostSessionClient::new(Arc::new(Observed(transport, updates.clone())));
    client.set_local_clipboard(NativeBridge::clipboard_supported());
    client.set_local_images(NativeBridge::clipboard_image_supported());
    client.connect(record, "fixture".into(), "fixture".into());
    let welcome = shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(7), async {
            loop {
                match events.recv().await.unwrap() {
                    Event::Connecting { .. } => (),
                    Event::Connected {
                        welcome,
                        transport: TransportKind::Iroh,
                        ..
                    } => break welcome,
                    _ => panic!("expected a direct QUIC session"),
                }
            }
        })
        .await
        .unwrap()
    });
    assert_eq!(*updates.clipboard_advertised.lock().unwrap(), Some(false));
    assert_eq!(*updates.image_advertised.lock().unwrap(), Some(false));
    let caps = welcome.capabilities;
    assert!(welcome.control_enabled && caps.keyboard);
    assert!(!welcome.clipboard_enabled && !caps.clipboard_text && !caps.clipboard_image);
    assert!(!caps.file_clipboard && !caps.file_clipboard_state && caps.clipboard_policy.is_none());
    assert!(client.grant_clipboard_text().is_none());
    host.check("inactive");
    host.check("quiet");
    assert!(updates.take().is_empty());
    assert_session_off();
    assert!(host.command("revoke") == "revoked");
    assert!(host.child.wait().unwrap().success());
    println!(
        "CHECK unavailable hello=0 welcome=0 control=1 grant=0 read=0 write=0 updates=0 revoked=1"
    );
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --access-checks"]
fn isolated_reconnect_access() {
    assert!(deskpane_iroh::loopback_only());
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(std::env::var_os("DESKPANE_PROFILE_DIR").is_some());
    assert_session_off();
    let mut link = Link::start();
    assert_eq!(
        *link.updates.clipboard_advertised.lock().unwrap(),
        Some(true)
    );
    let first = link.copy();
    link.delivered("pre-disconnect", &first, true);
    assert_eq!(link.paste_decision(), Paste::Now);
    let active = NativeBridge::clipboard_change_count();
    let generation = link.focus(true);
    for focused in [false, false, true, true] {
        assert_eq!(link.focus(focused), generation);
        assert_eq!(NativeBridge::clipboard_change_count(), active);
    }
    assert_eq!(link.paste_decision(), Paste::Now);
    assert_eq!(link.focus(false), generation);
    let blurred = link.updates.marker();
    assert!(link.owner.write(&blurred));
    sleep(Duration::from_millis(120));
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::Busy);
    assert_eq!(NativeBridge::clipboard_change_count(), active);
    assert_eq!(link.focus(true), generation);
    assert_eq!(link.paste_decision(), Paste::Wait);
    link.delivered("refocused", &blurred, true);
    assert_eq!(link.paste_decision(), Paste::Now);
    for copied in [false, true] {
        let old = NativeBridge::clipboard_change_count();
        link.host.check("block");
        link.policy(false);
        assert_session_off();
        if copied {
            assert!(link.owner.write("unshared"));
        }
        link.tick();
        assert_session_off();
        link.host.check("allow");
        link.policy(true);
        assert_ne!(old, NativeBridge::clipboard_change_count());
        assert_eq!(link.paste_decision(), Paste::Refuse(Undelivered::Failed));
        link.quiet(
            if copied {
                "private-copy"
            } else {
                "unknown-history"
            },
            true,
        );
        assert_eq!(link.paste_decision(), Paste::Refuse(Undelivered::Failed));
        let new = link.copy();
        link.delivered("after-regrant", &new, true);
        assert_eq!(link.paste_decision(), Paste::Now);
        println!(
            "CHECK regrant copied={} replay=0 stale_paste=0 fresh_paste=1",
            u8::from(copied)
        );
    }
    // Keep this owner alive even when the controller and its stream go away.
    let independent = Clipboard::open().unwrap();
    let mut changes = independent.subscribe();
    link.host.check("block");
    link.policy(false);
    assert_session_off();
    assert!(independent.write("during withdrawal"));
    link.quiet("blocked-before-reconnect", false);
    assert_session_off();
    link = link.reconnect_blocked();
    assert_session_off();
    assert!(independent.write("during blocked reconnect"));
    link.quiet("blocked-after-reconnect", false);
    assert_session_off();
    link.host.check("allow");
    link.policy(true);
    link.quiet("regrant-without-replay", true);
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::None);
    assert!(matches!(
        changes.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let fresh = link.copy();
    link.delivered("regranted-client-copy", &fresh, true);
    // An independent authorized reconnect must establish a new baseline too.
    link = link.reconnect(false);
    link.quiet("permitted-reconnect-baseline", true);
    assert_eq!(NativeBridge::clipboard_read_text(), ClipboardText::None);
    let mut native = link.owner.subscribe();
    let marker = uuid::Uuid::new_v4().to_string();
    link.host.check(&format!("copy {marker}"));
    link.receive(|e| matches!(e, Event::ClipboardUpdate(..)));
    let received = shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(2), native.recv())
            .await
            .unwrap()
            .unwrap()
    });
    assert!(received == marker);
    link.quiet("reconnected-host-copy-no-echo", true);
    let new = link.copy();
    link.delivered("reconnected-client-copy", &new, true);
    assert!(link.host.command("revoke") == "revoked");
    assert!(link.host.child.wait().unwrap().success());
    while !matches!(
        link.receive(|e| matches!(e, Event::HostError { .. } | Event::Disconnected { .. })),
        Event::Disconnected { .. }
    ) {}
    assert_session_off();
    assert!(independent.write("after revoke"));
    sleep(Duration::from_millis(200));
    link.tick();
    assert_session_off();
    assert!(link.updates.take().is_empty() && !link.authorized());
    println!("CHECK revoked read=0 write=0 updates=0 persisted_pairs=0");
}

fn sample_png() -> deskpane_host::clipboard_image::EncodedImage {
    marker_png(9)
}

fn marker_png(mut seed: u32) -> deskpane_host::clipboard_image::EncodedImage {
    use deskpane_host::clipboard_image::{ClipboardImage, EncodedImage};
    let rgba = (0..384 * 192 * 4)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect();
    let image = EncodedImage::encode(&ClipboardImage::new(384, 192, rgba).unwrap()).unwrap();
    assert!(image.png().len() > 128 * 1024);
    image
}

#[test]
#[ignore = "only through scripts/test-linux-clipboard.sh --access-checks"]
fn isolated_session_png() {
    use crate::model::clipboard::ImageSharing;
    assert!(deskpane_iroh::loopback_only());
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(std::env::var_os("DESKPANE_PROFILE_DIR").is_some());
    let wait = |mut ready: Box<dyn FnMut() -> bool + '_>| {
        let limit = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < limit);
            sleep(Duration::from_millis(15));
        }
    };
    let png = sample_png();
    let pixels = png.decode().unwrap();
    let mut local = DesktopClipboard::default();
    let (_grant, permission) = tokio::sync::watch::channel(());
    local.set_linux_text_permission(permission.clone());
    let owner = Clipboard::open().unwrap();
    assert!(NativeBridge::clipboard_image_supported());
    assert_session_off();
    assert!(local.write_image(png.clone(), 0).is_none());
    owner.write_png(&png, owner.count()).unwrap();
    local.set_access(ClipboardAccess::Active);
    let initial = local.change_count();
    let mut sync = ClipboardSyncController::new("private".into(), initial);
    sync.set_session_connected(true, true, initial);
    sync.images = ImageSharing::Yes;
    assert!(sync.poll(&mut local).is_none());
    assert!(matches!(local.read_image(), Ok(None)));
    let prepared = std::thread::spawn({
        let image = png.clone();
        move || NativeBridge::clipboard_prepare_image(image)
    })
    .join()
    .unwrap()
    .unwrap();
    let written = local.write_image(prepared, initial).unwrap();
    assert_ne!(initial, written);
    sync.host_image_written(1, written);
    wait(Box::new(
        || matches!(owner.png(),Ok(Some(data)) if data == *png.png()),
    ));
    assert_eq!(local.change_count(), written);
    assert!(sync.poll(&mut local).is_none());
    assert!(matches!(local.read_image(), Ok(None)));
    owner.write_png(&png, owner.count()).unwrap();
    wait(Box::new(|| {
        local.change_count() != written && local.pending().is_none()
    }));
    let copied = local.change_count();
    assert_eq!(local.read_text(), ClipboardText::None);
    // No bytes have been fetched by text or change-count polling.
    assert!(matches!(local.read_image(), Err(_)));
    let mut news = None;
    wait(Box::new(|| {
        news = sync.poll(&mut local);
        news.is_some()
    }));
    let Some(News::Image { read, .. }) = news else {
        panic!("expected PNG")
    };
    let decoded = std::thread::spawn(read).join().unwrap().unwrap();
    assert!(decoded.rgba() == pixels.rgba());
    assert_eq!(local.change_count(), copied);
    assert!(sync.poll(&mut local).is_none());
    assert!(owner.write("newer"));
    assert!(local.write_image(png.clone(), copied).is_none());
    wait(Box::new(|| {
        matches!(local.read_text(), ClipboardText::Text(_))
    }));
    assert!(matches!(local.read_image(), Ok(None)));
    let before = local.change_count();
    local.set_access(ClipboardAccess::Paused);
    assert!(owner.write_png(&png, owner.count()).is_some());
    assert!(local.read_image().is_err());
    assert!(local.write_image(png.clone(), before).is_none());
    local.set_access(ClipboardAccess::Active);
    wait(Box::new(|| local.change_count() != before));
    let old = local.change_count();
    assert!(local.read_image().is_err());
    local.set_access(ClipboardAccess::Off);
    assert_session_off();
    local.set_linux_text_permission(permission);
    local.set_access(ClipboardAccess::Active);
    assert_ne!(old, local.change_count());
    assert!(local.write_image(png, old).is_none());
    sleep(Duration::from_millis(150));
    assert!(matches!(local.read_image(), Ok(None)));
    local.set_access(ClipboardAccess::Off);
    println!(
        "CHECK png native_read=1 native_write=1 alpha=1 echo=0 stale_write=0 paused=1 retired=1"
    );
}

#[test]
#[ignore = "only on private loopback clipboard displays"]
fn isolated_quic_png() {
    use crate::transport::ImageAccess;
    use deskpane_protocol::ClipboardImageStage::{Applied, Rejected};
    let mut link = Link::start();
    let wait = |link: &mut Link, condition: &dyn Fn(&Link) -> bool| {
        let until = Instant::now() + Duration::from_secs(5);
        while !condition(link) {
            assert!(Instant::now() < until, "image deadline");
            sleep(Duration::from_millis(20));
            link.tick();
        }
    };
    let granted = |l: &Link| {
        l.controller.read_with(&l.app, |ctrl, _| {
            matches!(ctrl.host_client.image_access(), ImageAccess::Granted(_))
        })
    };
    wait(&mut link, &granted);
    assert!(link.authorized());
    println!("CHECK image_grant=true");
    let upload = |link: &mut Link, seed, interrupt: bool| {
        let image = marker_png(seed);
        let count = link.updates.images.lock().unwrap().len();
        if interrupt {
            *link.updates.stop_upload.lock().unwrap() = Some(None);
        }
        link.owner.write_png(&image, link.owner.count()).unwrap();
        wait(link, &|l| l.updates.images.lock().unwrap().len() > count);
        let id = link.updates.images.lock().unwrap()[count].clone();
        if interrupt {
            wait(link, &|l| {
                matches!(*l.updates.stop_upload.lock().unwrap(), Some(Some(_)))
            });
            link.host.check("clear");
            sleep(Duration::from_millis(100));
            link.updates
                .stop_upload
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .unwrap()
                .wake();
        }
        let Event::ClipboardImageAck(_, ack) =
            link.receive(|e| matches!(e, Event::ClipboardImageAck(..)))
        else {
            unreachable!()
        };
        assert!(ack.update_id == id);
        assert!(link.updates.streams.lock().unwrap().contains(&id));
        if interrupt {
            assert_eq!(ack.stage, Rejected);
            println!("CHECK clear_after_offer=true ack_match=true rejected=true");
        } else {
            assert_eq!(ack.stage, Applied);
            link.host.check(&format!("pixels {seed}"));
            println!("CHECK upload=true ack_match=true applied=true native_rgba=true");
        }
    };
    let seed = uuid::Uuid::new_v4().as_u128() as u32;
    upload(&mut link, seed, false);
    let other = seed.wrapping_add(1);
    link.host.check(&format!("png {other}"));
    let Event::ClipboardImageOffer(_, _, offer) =
        link.receive(|e| matches!(e, Event::ClipboardImageOffer(..)))
    else {
        unreachable!()
    };
    let Event::ClipboardImageReady(_, id, _) =
        link.receive(|e| matches!(e, Event::ClipboardImageReady(..)))
    else {
        unreachable!()
    };
    assert!(id == offer.update_id && link.updates.streams.lock().unwrap().contains(&id));
    let pixels = marker_png(other).decode().unwrap();
    wait(
        &mut link,
        &|l| matches!(l.owner.png(),Ok(Some(bytes)) if deskpane_host::clipboard_image::ClipboardImage::from_png(&bytes).unwrap()==pixels),
    );
    wait(&mut link, &|l| {
        l.updates
            .answers
            .lock()
            .unwrap()
            .iter()
            .any(|ack| ack.update_id == id && ack.stage == Applied)
    });
    for _ in 0..10 {
        sleep(Duration::from_millis(25));
        link.tick();
    }
    assert_eq!(link.updates.images.lock().unwrap().len(), 1);
    println!("CHECK download=true ack_match=true applied=true native_rgba=true echo=false");
    upload(&mut link, seed.wrapping_add(2), true);
    link.host.check("lock");
    wait(&mut link, &|l| !granted(l));
    link.host.check(&format!("png {}", seed.wrapping_add(3)));
    link.host.check("unlock");
    wait(&mut link, &granted);
    link.settle(|event| assert!(!matches!(event, Event::ClipboardImageOffer(..))));
    assert!(link.authorized());
    upload(&mut link, seed.wrapping_add(4), false);
    println!("CHECK locked_no_replay=true regrant_fresh=true");
    // Stop after a real prefix has crossed the stream. The client and
    // Host must both retire their jobs, even if the toggle races back on.
    let interrupted = marker_png(seed.wrapping_add(5));
    *link.updates.stop_upload.lock().unwrap() = Some(None);
    link.owner
        .write_png(&interrupted, link.owner.count())
        .unwrap();
    wait(&mut link, &|l| {
        matches!(*l.updates.stop_upload.lock().unwrap(), Some(Some(_)))
    });
    let old = link.updates.images.lock().unwrap().last().unwrap().clone();
    link.host.check("withdraw");
    wait(&mut link, &|l| !granted(l));
    link.updates
        .stop_upload
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .unwrap()
        .wake();
    let private = seed.wrapping_add(6);
    link.host.check(&format!("png {private}"));
    link.host.check("restore");
    wait(&mut link, &granted);
    link.settle(|event| {
        assert!(!matches!(event, Event::ClipboardImageOffer(..)));
        assert!(
            !matches!(event, Event::ClipboardImageAck(_, a) if a.update_id == old && a.stage == Applied)
        );
    });
    assert!(link.authorized());
    // Reading through another native connection confirms the private
    // selection survived a partially transmitted upload.
    link.host.check(&format!("verify {private}"));
    println!("CHECK upload_prefix=true withdrawn=true stale_applied=false private_preserved=true");
    upload(&mut link, seed.wrapping_add(7), false);
    link.host.check("saved-block");
    link.host.check("saved-allow");
    link.policy(true);
    wait(&mut link, &granted);
    upload(&mut link, seed.wrapping_add(8), false);
    println!("CHECK saved_off_on=true fresh=true");
    link.host.check("pause");
    // Match only the transition here. receive dispatches the full event so
    // consume_control sees the session and generation stamped by the reader.
    link.receive(|event| {
        matches!(event, Event::ControlStateChanged(_session_id, _generation, state) if !state.active)
    });
    assert!(!granted(&link));
    link.host.check("resume");
    link.receive(|event| {
        matches!(event, Event::ControlStateChanged(_session_id, _generation, state) if state.active)
    });
    wait(&mut link, &granted);
    upload(&mut link, seed.wrapping_add(9), false);
    link.host.check("stop-video");
    wait(&mut link, &|l| !granted(l));
    println!("CHECK pause_denied=true resume_fresh=true stopped_video_denied=true");
    assert!(link.host.command("revoke") == "revoked");
    assert!(link.host.child.wait().unwrap().success());
}
