//! Drive the real route and snapshot without a backend, worker or Portal.
use super::*;
use crate::linux::Routes;

pub(crate) struct Reader {
    routes: Routes,
    idle: broadcast::Sender<String>,
    pub rx: broadcast::Receiver<String>,
}

impl Reader {
    pub fn new() -> Self {
        let (idle, rx) = broadcast::channel(1);
        Self {
            routes: Routes::default(),
            idle,
            rx,
        }
    }

    pub fn update(&mut self, active: bool) -> bool {
        self.routes.update_reader(active, &mut self.rx, &self.idle, || {
            Some(Clipboard::prepare(false, next_count(), mpsc::sync_channel(1).0))
        })
    }

    pub fn open_with_copy(&mut self, text: &str) -> broadcast::Sender<String> {
        let mut source = None;
        assert!(!self.routes.update_reader(true, &mut self.rx, &self.idle, || {
            let clipboard = Clipboard::prepare(false, next_count(), mpsc::sync_channel(1).0);
            let (ready, started) = mpsc::channel();
            // The backend has drained the old selection without reading its bytes.
            Snapshot::signal_ready(&clipboard.latest, 10, ready).unwrap();
            {
                let mut snapshot = clipboard.latest.lock().unwrap();
                assert_eq!(snapshot.selection, 10);
                assert_eq!(snapshot.text, TextRead::None);
                for change in [Change::Busy, Change::Text(text.as_bytes().to_vec(), None)] {
                    snapshot.apply(11, change, &clipboard.changes, &clipboard.images);
                }
            }
            // Even the ready notification has not been collected until now.
            started.try_recv().unwrap();
            source = Some(clipboard.changes.clone());
            Some(clipboard)
        }));
        source.unwrap()
    }

    pub fn live(&self) -> Arc<AtomicBool> {
        self.routes.clipboard.as_ref().unwrap().live.clone()
    }

    pub fn begin(&self, selection: u64) -> impl FnOnce(&str) + use<> {
        let c = self.routes.clipboard.as_ref().unwrap();
        let (latest, changes, images) = (c.latest.clone(), c.changes.clone(), c.images.clone());
        latest
            .lock()
            .unwrap()
            .apply(selection, Change::Busy, &changes, &images);
        // Even a worker already past its final live check can only publish
        // on the channel it captured before the read.
        move |text| {
            latest.lock().unwrap().apply(
                selection,
                Change::Text(text.as_bytes().to_vec(), None),
                &changes,
                &images,
            );
        }
    }
}

#[test]
fn failed_open_releases_listener() {
    let mut reader = Reader::new();
    let mut failed = None;
    assert!(!reader.routes.update_reader(true, &mut reader.rx, &reader.idle, || {
        let c = Clipboard::prepare(false, next_count(), mpsc::sync_channel(1).0);
        failed = Some((c.live.clone(), c.changes.clone()));
        None
    }));
    let (live, source) = failed.unwrap();
    assert!(!live.load(Ordering::Acquire));
    assert_eq!(source.receiver_count(), 0);
    assert!(reader.rx.same_channel(&reader.idle.subscribe()));
    assert!(!reader.routes.update_reader(true, &mut reader.rx, &reader.idle, || unreachable!()));
    assert!(!reader.update(false));
    assert!(!reader.update(true));
    assert!(reader.live().load(Ordering::Acquire));
}

impl Reader {
    pub fn open_with_image(&mut self, generation: u64) -> InitialImages {
        let mut initial = InitialImages::new(true, generation, generation).unwrap();
        assert_ne!(generation, 0);
        assert!(!self.routes.update_reader(true, &mut self.rx, &self.idle, || {
            let c = Clipboard::prepare(false, next_count(), mpsc::sync_channel(1).0);
            initial.listen(&c);
            let (ready, started) = mpsc::channel();
            Snapshot::signal_ready(&c.latest, 10, ready).unwrap();
            {
                let mut s = c.latest.lock().unwrap();
                assert!(!s.png_offered && s.png.is_none());
                s.apply(11, Change::PngOffer, &c.changes, &c.images);
                assert!(s.png.is_none());
            }
            started.try_recv().unwrap();
            Some(c)
        }));
        initial
    }

    pub fn subscribe_images(&self) -> broadcast::Receiver<()> {
        self.routes.clipboard.as_ref().unwrap().subscribe_images()
    }

    pub fn offer_image(&self, id: u64) -> (Selection, impl FnOnce() + use<>) {
        let c = self.routes.clipboard.as_ref().unwrap();
        let (latest, changes, images) = (c.latest.clone(), c.changes.clone(), c.images.clone());
        latest.lock().unwrap().apply(id, Change::PngOffer, &changes, &images);
        (self.selection(), move || {
            latest.lock().unwrap().apply(id, Change::Png(pixel()), &changes, &images);
        })
    }

    pub fn selection(&self) -> Selection {
        self.routes.clipboard.as_ref().unwrap()
            .selection(tokio::sync::watch::channel(false).1).unwrap()
    }

    pub fn check_pixel(&self) {
        let c = self.routes.clipboard.as_ref().unwrap();
        let selection = self.selection();
        let mut s = c.latest.lock().unwrap();
        assert_eq!(s.selection, 11);
        s.apply(11, Change::Png(pixel()), &c.changes, &c.images);
        drop(s);
        let owner = Arc::new(());
        assert_eq!(selection.read(&Arc::downgrade(&owner)).unwrap().unwrap(), image());
    }
}

fn image() -> crate::clipboard_image::ClipboardImage {
    crate::clipboard_image::ClipboardImage::new(1, 1, vec![7, 9, 11, 255]).unwrap()
}

fn pixel() -> Vec<u8> {
    crate::clipboard_image::EncodedImage::encode(&image()).unwrap().png().to_vec()
}

#[test]
fn image_grant_boundaries() {
    let (tx, requests) = mpsc::sync_channel(1);
    let c = Clipboard::prepare(false, next_count(), tx);
    for (negotiated, current, policy) in [(false, 1, 1), (true, 0, 0), (true, 2, 1)] {
        assert!(InitialImages::new(negotiated, current, policy).is_none());
    }
    let offer = |id| c.latest.lock().unwrap().apply(id, Change::PngOffer, &c.changes, &c.images);
    offer(1);
    assert_eq!(c.images.receiver_count(), 0);
    let listen = || {
        let mut initial = InitialImages::new(true, 2, 2).unwrap();
        initial.listen(&c);
        initial
    };
    let mut rx = listen().receiver(2, Some(&c.live)).unwrap();
    assert!(matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    let wrong_generation = listen();
    let wrong_route = listen();
    let revoked = listen();
    offer(2);
    assert!(wrong_generation.receiver(3, Some(&c.live)).is_none());
    assert!(wrong_route.receiver(2, Some(&Arc::new(AtomicBool::new(true)))).is_none());
    rx.try_recv().unwrap();
    offer(3);
    rx.try_recv().unwrap();
    drop(rx);
    c.live.store(false, Ordering::Release);
    assert!(revoked.receiver(2, Some(&c.live)).is_none());
    assert_eq!(c.images.receiver_count(), 0);
    assert!(matches!(requests.try_recv(), Err(mpsc::TryRecvError::Empty)));
}
