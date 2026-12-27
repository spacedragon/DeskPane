//! Withdrawing an image races its offer. Both need the outbound lock, so one
//! of them is first. No network, and nothing but the test takes from the queue.
use super::*;
use deskpane_host::clipboard_image::ClipboardImage;

struct Rig {
    client: HostSessionClient,
    outbound: Arc<Mutex<DesktopOutbound>>,
    _events: async_channel::Receiver<HostClientEvent>,
}

impl Rig {
    fn new() -> Self {
        #[cfg(target_os = "macos")]
        NativeBridge::isolate_test_process();
        let (client, events) = HostSessionClient::memory_text_session(Some(1));
        let outbound = client.active.lock().as_ref().unwrap().outbound.clone();
        outbound.lock().images = Images::Granted(watch::channel(()).0);
        Self { client, outbound, _events: events }
    }

    /// Its conversion takes until the sender is used.
    fn share(&self, id: &str) -> (ImageJob, std::sync::mpsc::Sender<()>) {
        let ImageAccess::Granted(grant) = self.client.image_access() else { panic!("no images") };
        let (open, gate) = std::sync::mpsc::channel();
        let read = Box::new(move || {
            gate.recv().unwrap();
            ClipboardImage::new(1, 1, vec![1, 2, 3, 255])
        });
        (self.client.share_image(&grant, id.into(), "client".into(), read, Default::default()).unwrap(), open)
    }

    fn until_offered(&self, id: &str) {
        let began = Instant::now();
        while self.outbound.lock().image_answers.as_ref().is_none_or(|(offered, _)| offered != id) {
            assert!(began.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn leaving(&self) -> Vec<String> {
        self.client.memory_sent().into_iter().filter_map(|body| match body {
            MessageBody::ClipboardImageOffer(offer) => Some(offer.update_id),
            _ => None,
        }).collect()
    }
}

#[test]
fn an_image_is_withdrawn_only_before_its_offer_left() {
    let rig = Rig::new();
    // Still converting.
    let (job, open) = rig.share("converting");
    assert!(rig.client.withdraw_image("converting", job).is_none());
    open.send(()).unwrap();

    // The offer waits behind other messages, which stay.
    let (job, open) = rig.share("queued");
    open.send(()).unwrap();
    rig.until_offered("queued");
    rig.outbound.lock().queue.push(WireMessage::v1(MessageBody::ClipboardImageOffer(
        deskpane_protocol::ClipboardImageOffer {
            update_id: "another".into(), source_device_id: "client".into(), host_seq: None,
            width: 1, height: 1, size_bytes: 1, sha256: String::new(),
        },
    )));
    assert!(rig.client.withdraw_image("queued", job).is_none());
    assert!(rig.outbound.lock().image_answers.is_none());
    assert_eq!(rig.leaving(), ["another"]);

    // The Host may have it.
    let (job, open) = rig.share("sent");
    open.send(()).unwrap();
    rig.until_offered("sent");
    assert_eq!(rig.leaving(), ["sent"]);
    let job = rig.client.withdraw_image("sent", job).expect("the Host decides now");
    assert!(rig.outbound.lock().image_answers.is_some());
    drop(job);
    assert!(rig.leaving().is_empty());
}

/// The conversion is over, and the task is about to make the offer. Aborting
/// it does not help, because it waits for nothing but the lock.
#[test]
fn an_unwanted_image_is_not_offered_at_the_last_moment() {
    let rig = Rig::new();
    let (job, open) = rig.share("late");
    let guard = rig.outbound.lock();
    open.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    drop(job);
    drop(guard);
    std::thread::sleep(Duration::from_millis(300));
    assert!(rig.outbound.lock().image_answers.is_none());
    assert!(rig.leaving().is_empty(), "offered after all");
}
