//! One desktop binding per worker. Only the D3D device, protected immediate
//! context and leased copies cross threads, never an acquired DXGI resource.
use super::{
    AcquireSample, CaptureGeneration, RecoveryControl, SnapshotResult, StreamPipelineConfig,
};
use crate::{
    capture::{
        dxgi::{current_desktop_id, DxgiCaptureBackend},
        CaptureError,
    },
    color::d3d11_nv12::Plan1CursorOverlay,
    CaptureBackend,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::{
    Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D},
    System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
};

pub(super) struct Image {
    pub width: u32,
    pub height: u32,
    pub texture: Arc<ID3D11Texture2D>,
    pub capture_ts_us: u64,
    pub present_at: Option<Instant>,
    pub force_idr: bool,
    pub overlay: Option<Plan1CursorOverlay>,
}

struct Update {
    sample: AcquireSample,
    image: Option<Image>,
    replacement: Option<CaptureGeneration>,
}

impl Update {
    fn new(sample: AcquireSample, generation: &mut CaptureGeneration) -> Self {
        let replacement = sample.missing_texture.then(|| {
            generation.retire();
            *generation = CaptureGeneration::default();
            generation.clone()
        });
        Self {
            sample,
            image: None,
            replacement,
        }
    }

    fn apply(self, generation: &mut CaptureGeneration) -> (AcquireSample, Option<Image>) {
        if let Some(next) = self.replacement {
            *generation = next;
        }
        (self.sample, self.image)
    }

    fn idle() -> Self {
        Self {
            sample: AcquireSample {
                wait_timeout: true,
                source_updates: Some(0),
                ..Default::default()
            },
            image: None,
            replacement: None,
        }
    }

    fn replace(&mut self, older: Self) {
        // A valid image may overtake a missing present before the next
        // encoder poll. Carry the discontinuity along with the new image.
        if self.replacement.is_none() {
            self.replacement = older.replacement;
        }
        self.sample.missing_texture |= older.sample.missing_texture;
        self.sample.source_updates = Some(
            self.sample
                .source_updates
                .unwrap_or(0)
                .saturating_add(older.sample.source_updates.unwrap_or(0)),
        );
        if let (Some(image), Some(old)) = (&mut self.image, older.image) {
            image.force_idr |= old.force_idr;
            if self.sample.pointer_only && !older.sample.pointer_only {
                // The pointer refers to the same backing image. Account for
                // its desktop update even when the encoder was busy.
                self.sample.pointer_only = false;
                self.sample.foreground = older.sample.foreground;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Invalidation {
    DuplicationLost,
    Boundary,
}

pub(super) fn duplication_lost(error: &CaptureError) -> bool {
    matches!(error, CaptureError::AccessLost(reason) if reason == "DXGI_ERROR_ACCESS_LOST")
}

#[derive(Default)]
struct Slot {
    update: Option<Result<Update, CaptureError>>,
    deadline: Option<Instant>,
}

#[derive(Default)]
struct Mailbox {
    pending: Mutex<Slot>,
    ready: Condvar,
    stop: AtomicBool,
    invalid: OnceLock<Invalidation>,
}

impl Mailbox {
    fn invalidate(&self, error: Option<&CaptureError>) {
        // Both cases retire all pixels. Only a lost duplication can keep
        // the input binding, and only after checking the desktop again.
        let _ = self.invalid.set(if error.is_some_and(duplication_lost) {
            Invalidation::DuplicationLost
        } else {
            Invalidation::Boundary
        });
    }

    fn publish(&self, mut update: Result<Update, CaptureError>) {
        let mut pending = self.pending.lock().unwrap();
        if let (Ok(new), Some(Ok(old))) = (&mut update, pending.update.take()) {
            new.replace(old);
        }
        pending.update = Some(update);
        pending.deadline = None;
        self.ready.notify_one();
    }

    fn take(&self, ms: u32) -> Result<Update, CaptureError> {
        let mut pending = self.pending.lock().unwrap();
        if ms != 0 && pending.update.is_none() {
            let budget = Duration::from_millis(ms.into());
            pending.deadline = Some(Instant::now() + budget);
            pending = self
                .ready
                .wait_timeout_while(pending, budget, |slot| {
                    slot.update.is_none() && self.invalid.get().is_none()
                })
                .unwrap()
                .0;
            pending.deadline = None;
        }
        pending.update.take().unwrap_or_else(|| Ok(Update::idle()))
    }

    fn deadline(&self) -> Option<Instant> {
        self.pending.lock().unwrap().deadline
    }

    fn stopped_error(&self) -> CaptureError {
        // A terminal publish can race the consumer between take and
        // is_finished. The recorded terminal reason survives thread exit.
        match self.invalid.get() {
            Some(Invalidation::DuplicationLost) => {
                CaptureError::AccessLost("DXGI_ERROR_ACCESS_LOST".into())
            }
            _ => CaptureError::AccessLost("capture worker stopped".into()),
        }
    }
}

// Leave a millisecond for driver return and scheduling. DXGI waits are
// integral milliseconds and cannot be cancelled once in progress.
fn driver_wait(deadline: Option<Instant>, now: Instant) -> u32 {
    let remaining = deadline.map_or(Duration::ZERO, |end| end.saturating_duration_since(now));
    if remaining <= Duration::from_millis(2) {
        return 0;
    }
    (remaining.as_millis() - 1).min(8) as u32
}

struct Source {
    generation: CaptureGeneration,
    dxgi: DxgiCaptureBackend,
    control: Option<Arc<RecoveryControl>>,
    masked: bool,
    cursor: bool,
    initial_fps: u32,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.generation.retire();
    }
}

impl Source {
    fn poll(&mut self, timeout: impl FnOnce() -> u32) -> Result<Update, CaptureError> {
        let capture = &mut self.dxgi;
        let control = self.control.as_deref();
        capture.foreground = control.and_then(RecoveryControl::foreground);
        let ticket = control
            .filter(|_| capture.ordinary() && !self.masked)
            .and_then(|c| c.preview.begin());
        let fresh = capture
            .acquire_frame(timeout())
            .inspect_err(|_| self.generation.retire())?;
        let sample = capture.sample;
        if sample.protected && !self.masked {
            self.generation.retire();
        }
        let mut update = Update::new(sample, &mut self.generation);
        if let Some(c) = control {
            if !capture.ordinary() || sample.protected || sample.missing_texture {
                c.preview.clear();
            } else if let Some((ticket, frame)) = ticket
                .zip(fresh.as_ref())
                .filter(|_| sample.new_preview_image())
            {
                c.preview.sample(ticket, || {
                    if !capture.still_current() {
                        return None;
                    }
                    crate::preview::readback(&frame.texture).filter(|_| capture.still_current())
                });
            }
        }
        update.image = fresh.map(|frame| Image {
            width: frame.width,
            height: frame.height,
            texture: capture.lease(),
            capture_ts_us: frame.capture_ts_us,
            present_at: frame.present_at,
            force_idr: frame.force_idr,
            overlay: self
                .cursor
                .then(|| capture.plan1_cursor_overlay())
                .flatten(),
        });
        Ok(update)
    }

    fn run(&mut self, mailbox: &Mailbox) {
        let timer = super::pacing::DueTimer::new();
        let mut first = true;
        while !mailbox.stop.load(Ordering::Acquire) {
            // AcquireNextFrame can hold the protected immediate context for
            // the whole wait. Only block inside DXGI while the encoder is
            // asleep. During conversion/encode, wait outside the driver.
            // Do not immediately poll again after publishing an update. Ask
            // for at most a quarter of a frame interval between busy polls.
            let deadline = mailbox.deadline();
            if !first && driver_wait(deadline, Instant::now()) == 0 {
                let fps = self
                    .control
                    .as_ref()
                    .map(|ctrl| ctrl.target_fps.load(Ordering::Acquire))
                    .filter(|fps| *fps != 0)
                    .unwrap_or(self.initial_fps);
                let idle = Duration::from_micros((250_000 / fps.max(1)).min(2_000).into());
                let idle = if deadline.is_some() {
                    idle.min(Duration::from_micros(500))
                } else {
                    idle
                };
                if timer.is_high_resolution() {
                    timer.sleep_for(idle);
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            first = false;
            // Never reuse a budget observed before a sleep or a previous poll.
            let update = self.poll(|| driver_wait(mailbox.deadline(), Instant::now()));
            if mailbox.stop.load(Ordering::Acquire) {
                break;
            }
            let terminal = match &update {
                Ok(u) => {
                    if u.image.is_none()
                        && u.sample.wait_timeout
                        && u.sample.snapshot == SnapshotResult::NotAttempted
                    {
                        continue;
                    }
                    let mask_edge = u.sample.protected && !self.masked;
                    if !u.sample.wait_timeout {
                        self.masked = u.sample.protected;
                    }
                    mask_edge
                }
                Err(_) => true,
            };
            if terminal {
                // Fence delayed encoder output before clearing previews or
                // notifying the consumer.
                mailbox.invalidate(update.as_ref().err());
                if let Some(control) = &self.control {
                    control.preview.clear();
                }
            }
            mailbox.publish(update);
            if terminal {
                break;
            }
        }
    }
}

struct Binding {
    generation: CaptureGeneration,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dimensions: (u32, u32),
    desktop: u64,
    ordinary: bool,
}

impl From<&Source> for Binding {
    fn from(source: &Source) -> Self {
        let c = &source.dxgi;
        Self {
            generation: source.generation.clone(),
            device: c.device().clone(),
            context: c.context().clone(),
            dimensions: c.dimensions(),
            desktop: c.desktop_id(),
            ordinary: c.ordinary(),
        }
    }
}

enum Driver {
    Worker(Arc<Mailbox>, Option<JoinHandle<()>>),
    Inline(Box<Source>),
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Self::Worker(mailbox, handle) = self {
            mailbox.stop.store(true, Ordering::Release);
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
        }
    }
}

pub(super) struct Capture {
    driver: Driver,
    binding: Binding,
    pub sample: AcquireSample,
}

impl Capture {
    pub fn new(
        config: &StreamPipelineConfig,
        display: String,
        masked: bool,
    ) -> Result<Self, String> {
        let id = config.stream_id;
        let initial_fps = config.max_fps;
        let control = config.recovery.clone();
        let cursor = config.cursor_mode == deskpane_protocol::StreamCursorMode::RemoteOnly;
        let open = move |display| -> Result<Source, String> {
            Ok(Source {
                generation: CaptureGeneration::default(),
                dxgi: DxgiCaptureBackend::new(id, display)?,
                control: control.clone(),
                masked,
                cursor,
                initial_fps,
            })
        };
        let mailbox = Arc::new(Mailbox::default());
        let target = mailbox.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let start = open.clone();
        let output = display.clone();
        let worker = thread::Builder::new()
            .name(format!("deskpane-dxgi-s{id}"))
            .spawn(move || {
                if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                    return;
                }
                struct Com;
                impl Drop for Com {
                    fn drop(&mut self) {
                        unsafe { CoUninitialize() }
                    }
                }
                let _com = Com;
                let mut source = match start(output) {
                    Ok(source) => source,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                if !source.dxgi.parallel_safe() {
                    return;
                }
                if tx.send(Ok(Binding::from(&source))).is_ok() {
                    // A panic must not leave a reusable picture behind.
                    struct Invalidate<'a>(&'a Mailbox);
                    impl Drop for Invalidate<'_> {
                        fn drop(&mut self) {
                            self.0.invalidate(None);
                            self.0.ready.notify_one();
                        }
                    }
                    let _invalidate = Invalidate(&target);
                    source.run(&target);
                }
            });
        if let Ok(worker) = worker {
            if let Ok(result) = rx.recv() {
                let driver = Driver::Worker(mailbox, Some(worker));
                return Ok(Self {
                    driver,
                    binding: result?,
                    sample: Default::default(),
                });
            }
            let _ = worker.join();
        }
        tracing::warn!("parallel capture unavailable, using inline DXGI");
        let source = open(display)?;
        Ok(Self {
            binding: Binding::from(&source),
            driver: Driver::Inline(Box::new(source)),
            sample: Default::default(),
        })
    }

    pub fn acquire_frame(&mut self, ms: u32) -> Result<Option<Image>, CaptureError> {
        let update = match &mut self.driver {
            Driver::Worker(mailbox, worker) => {
                let update = mailbox.take(ms)?;
                if !update.sample.protected && worker.as_ref().is_some_and(|w| w.is_finished()) {
                    return Err(mailbox.stopped_error());
                }
                update
            }
            Driver::Inline(source) => {
                let update = source.poll(|| ms)?;
                if !update.sample.wait_timeout {
                    source.masked = update.sample.protected;
                }
                update
            }
        };
        let (sample, image) = update.apply(&mut self.binding.generation);
        self.sample = sample;
        Ok(image)
    }

    pub fn generation(&self) -> &CaptureGeneration {
        &self.binding.generation
    }

    fn invalidation(&self) -> Option<Invalidation> {
        match &self.driver {
            Driver::Worker(m, _) => m.invalid.get().copied(),
            Driver::Inline(_) => None,
        }
    }

    pub fn still_current(&self) -> bool {
        current_desktop_id() == Ok(self.binding.desktop) && self.invalidation().is_none()
    }

    pub fn can_restart_media(&self) -> bool {
        can_keep_input(
            self.invalidation(),
            current_desktop_id(),
            self.binding.desktop,
        )
    }

    pub fn lost_duplication(&self) -> bool {
        self.invalidation() == Some(Invalidation::DuplicationLost)
    }

    pub fn ordinary(&self) -> bool {
        self.binding.ordinary
    }
    pub fn desktop_id(&self) -> u64 {
        self.binding.desktop
    }
    pub fn device(&self) -> &ID3D11Device {
        &self.binding.device
    }
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.binding.context
    }
    pub fn dimensions(&self) -> (u32, u32) {
        self.binding.dimensions
    }
}

fn can_keep_input(reason: Option<Invalidation>, desktop: Result<u64, String>, bound: u64) -> bool {
    desktop == Ok(bound) && reason != Some(Invalidation::Boundary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(count: u32) -> Update {
        Update {
            sample: AcquireSample {
                source_updates: Some(count),
                fps: count,
                ..Default::default()
            },
            image: None,
            replacement: None,
        }
    }

    #[test]
    fn one_missing_present_revokes_the_old_generation_in_both_drivers() {
        for worker in [false, true] {
            let mut source = CaptureGeneration::default();
            let mut encoder = source.clone();
            let old = encoder.clone();
            let gap = Update::new(
                AcquireSample {
                    missing_texture: true,
                    ..Default::default()
                },
                &mut source,
            );
            assert!(!old.current());
            assert!(source.current());
            let next = Update::new(AcquireSample::default(), &mut source);
            let delivered = if worker {
                let mailbox = Mailbox::default();
                mailbox.publish(Ok(gap));
                mailbox.publish(Ok(next));
                mailbox.take(0).unwrap()
            } else {
                assert!(gap.apply(&mut encoder).0.missing_texture);
                next
            };
            assert_eq!(delivered.apply(&mut encoder).0.missing_texture, worker);
            assert!(encoder.current());
            assert!(!old.current());
            source.retire();
            assert!(!encoder.current());
        }
    }

    #[test]
    fn worker_exit_preserves_the_reason_for_retiring_captured_pixels() {
        let lost = CaptureError::AccessLost("DXGI_ERROR_ACCESS_LOST".into());
        let changed = CaptureError::AccessLost("input desktop changed or unavailable".into());
        for (error, expected) in [
            (Some(&lost), Invalidation::DuplicationLost),
            (Some(&changed), Invalidation::Boundary),
            (None, Invalidation::Boundary),
        ] {
            let mailbox = Mailbox::default();
            mailbox.invalidate(error);
            mailbox.invalidate(None);
            assert_eq!(mailbox.invalid.get(), Some(&expected));
            let reason = mailbox.invalid.get().copied();
            assert_eq!(
                can_keep_input(reason, Ok(7), 7),
                expected == Invalidation::DuplicationLost
            );
            assert!(!can_keep_input(reason, Ok(8), 7));
            assert!(!can_keep_input(reason, Err("unknown".into()), 7));
        }
    }

    #[test]
    fn loss_between_take_and_worker_exit_keeps_only_verified_input() {
        let mailbox = Mailbox::default();
        mailbox.publish(Ok(update(1)));
        let _taken = mailbox.take(0).unwrap();
        let lost = CaptureError::AccessLost("DXGI_ERROR_ACCESS_LOST".into());
        mailbox.invalidate(Some(&lost));
        mailbox.publish(Err(lost));
        mailbox.invalidate(None);
        let error = mailbox.stopped_error();
        assert!(duplication_lost(&error));
        let reason = mailbox.invalid.get().copied();
        assert!(can_keep_input(reason, Ok(7), 7));
        assert!(!can_keep_input(reason, Ok(8), 7));
        assert!(!can_keep_input(reason, Err("unknown".into()), 7));
        assert!(!duplication_lost(&Mailbox::default().stopped_error()));
    }

    #[test]
    fn a_poll_that_outlives_its_consumer_cannot_renew_the_driver_budget() {
        let now = Instant::now();
        let deadline = Some(now + Duration::from_millis(8));
        assert_eq!(driver_wait(None, now), 0);
        assert_eq!(driver_wait(deadline, now), 7);
        assert_eq!(driver_wait(deadline, now + Duration::from_millis(6)), 0);
        assert_eq!(driver_wait(deadline, now + Duration::from_millis(9)), 0);
        assert_eq!(driver_wait(Some(now + Duration::from_millis(2)), now), 0);
        assert_eq!(driver_wait(Some(now + Duration::from_millis(33)), now), 8);
        let mailbox = Mailbox::default();
        // The driver returns after the consumer has already timed out.
        assert!(mailbox.take(2).unwrap().sample.wait_timeout);
        assert!(mailbox.deadline().is_none());
        mailbox.publish(Ok(update(3)));
        assert_eq!(driver_wait(mailbox.deadline(), Instant::now()), 0);
        assert_eq!(mailbox.take(0).unwrap().sample.fps, 3);
    }

    #[test]
    fn slow_consumer_sees_only_the_latest_poll_and_all_present_counts() {
        let mailbox = Mailbox::default();
        for n in 1..=100 {
            mailbox.publish(Ok(update(n)));
        }
        let sample = mailbox.take(0).unwrap().sample;
        assert_eq!(sample.fps, 100);
        assert_eq!(sample.source_updates, Some(5050));
        assert!(mailbox.take(0).unwrap().sample.wait_timeout);
    }

    #[test]
    fn invalidation_discards_backlog_and_wakes_an_idle_consumer() {
        let mailbox = Arc::new(Mailbox::default());
        mailbox.publish(Ok(update(1)));
        mailbox.publish(Err(CaptureError::AccessLost("gone".into())));
        assert!(matches!(mailbox.take(0), Err(CaptureError::AccessLost(_))));
        let waiter = mailbox.clone();
        let worker = thread::spawn(move || waiter.take(5000).unwrap().sample);
        let deadline = Instant::now() + Duration::from_secs(2);
        while mailbox.deadline().is_none() {
            assert!(Instant::now() < deadline, "consumer did not enter wait");
            thread::yield_now();
        }
        mailbox.publish(Ok(update(2)));
        assert!(mailbox.deadline().is_none());
        assert_eq!(worker.join().unwrap().source_updates, Some(2));
    }

    #[test]
    fn busy_encoder_never_requests_a_blocking_driver_wait() {
        let mailbox = Mailbox::default();
        mailbox.publish(Ok(update(1)));
        assert_eq!(mailbox.take(8).unwrap().sample.fps, 1);
        assert!(mailbox.deadline().is_none());
        assert!(mailbox.take(0).unwrap().sample.wait_timeout);
        assert!(mailbox.deadline().is_none());
        assert!(mailbox.take(1).unwrap().sample.wait_timeout);
        assert!(mailbox.deadline().is_none());
    }

    #[test]
    fn teardown_stops_and_joins_the_producer_even_with_a_full_slot() {
        let mailbox = Arc::new(Mailbox::default());
        let worker = mailbox.clone();
        let handle = thread::spawn(move || {
            worker.publish(Ok(update(1)));
            while !worker.stop.load(Ordering::Acquire) {
                thread::yield_now();
            }
        });
        drop(Driver::Worker(mailbox.clone(), Some(handle)));
        assert_eq!(Arc::strong_count(&mailbox), 1);
        assert_eq!(mailbox.take(0).unwrap().sample.fps, 1);
    }
}
