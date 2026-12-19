//! The unprivileged half of "Download and install": fetch the pinned archive,
//! check it, and hand it to the elevated helper. The helper copies the
//! archive into its protected folder and checks it again before use, so a
//! change to the downloaded file after this check cannot reach Windows.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Outcome, Release, verify_archive};

/// `ERROR_CANCELLED`: the user declined the Windows prompt.
pub const UAC_CANCELLED: i32 = 1223;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Downloading(u8),
    /// The Windows prompt is open, or the helper is installing.
    WaitingForWindows,
}

/// The parts that reach the network and the elevated helper.
pub trait Fetcher {
    /// Writes `url` to `dest`. `progress` gets bytes so far and the
    /// announced size, and cancels by returning false.
    fn download(
        &mut self,
        url: &str,
        dest: &Path,
        limit: u64,
        progress: &mut dyn FnMut(u64, Option<u64>) -> bool,
    ) -> io::Result<()>;
    /// Runs the elevated helper on `archive` and returns its exit code.
    fn elevate(&mut self, archive: &Path) -> io::Result<u32>;
}

/// Downloads into `dir`, which must be new and empty, and removes it again.
pub fn fetch_and_install(
    fetcher: &mut dyn Fetcher,
    release: &Release,
    dir: &Path,
    step: &mut dyn FnMut(Step),
    cancel: &AtomicBool,
) -> Outcome {
    let outcome = run(fetcher, release, dir, step, cancel);
    let _ = std::fs::remove_dir_all(dir);
    outcome
}

fn run(
    fetcher: &mut dyn Fetcher,
    release: &Release,
    dir: &Path,
    step: &mut dyn FnMut(Step),
    cancel: &AtomicBool,
) -> Outcome {
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!("cannot create the download folder: {e}");
        return Outcome::Failed;
    }
    let archive = dir.join(release.archive_name);
    step(Step::Downloading(0));
    let mut last = 0;
    let mut progress = |done: u64, total: Option<u64>| {
        let total = total.unwrap_or(release.archive_size).max(1);
        let percent = (done.saturating_mul(100) / total).min(100) as u8;
        if percent != last {
            last = percent;
            step(Step::Downloading(percent));
        }
        !cancel.load(Ordering::Relaxed)
    };
    // A little headroom, so that a larger file fails the checksum, not the transfer.
    match fetcher.download(release.url, &archive, release.archive_size * 2, &mut progress) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::Interrupted || cancel.load(Ordering::Relaxed) => {
            return Outcome::Cancelled;
        }
        Err(e) => {
            tracing::warn!("download failed: {e}");
            return Outcome::DownloadFailed;
        }
    }
    let checked = std::fs::read(&archive)
        .map_err(|_| Outcome::DownloadFailed)
        .and_then(|bytes| verify_archive(release, &bytes));
    if let Err(outcome) = checked {
        return outcome;
    }
    if cancel.load(Ordering::Relaxed) {
        return Outcome::Cancelled;
    }
    step(Step::WaitingForWindows);
    match fetcher.elevate(&archive) {
        Ok(code) => Outcome::from_code(code),
        Err(e) if e.raw_os_error() == Some(UAC_CANCELLED) => Outcome::Cancelled,
        Err(e) => {
            tracing::warn!("the installation helper did not run: {e}");
            Outcome::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_driver::PINNED;

    struct Fake {
        body: Vec<u8>,
        download_error: Option<io::ErrorKind>,
        elevate: Option<io::Result<u32>>,
        elevated: Vec<std::path::PathBuf>,
    }

    impl Fake {
        fn new(body: Vec<u8>, elevate: io::Result<u32>) -> Self {
            Self { body, download_error: None, elevate: Some(elevate), elevated: Vec::new() }
        }
    }

    impl Fetcher for Fake {
        fn download(
            &mut self,
            url: &str,
            dest: &Path,
            _limit: u64,
            progress: &mut dyn FnMut(u64, Option<u64>) -> bool,
        ) -> io::Result<()> {
            assert_eq!(url, PINNED.url);
            if let Some(kind) = self.download_error {
                return Err(kind.into());
            }
            let total = self.body.len() as u64;
            if !progress(total / 2, Some(total)) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            std::fs::write(dest, &self.body)?;
            progress(total, Some(total));
            Ok(())
        }

        fn elevate(&mut self, archive: &Path) -> io::Result<u32> {
            assert_eq!(std::fs::read(archive)?, self.body, "the helper gets the checked file");
            self.elevated.push(archive.to_owned());
            self.elevate.take().expect("elevated once")
        }
    }

    /// A release whose pin matches `body`, so tests never need the real zip.
    fn release_for(body: &[u8]) -> Release {
        let digest: &'static str = Box::leak(crate::display_driver::sha256_hex(body).into_boxed_str());
        Release { archive_size: body.len() as u64, archive_sha256: digest, ..PINNED }
    }

    fn folder(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("deskpane-fetch-{name}-{}", uuid::Uuid::new_v4()))
    }

    fn go(fake: &mut Fake, release: &Release, cancel: bool) -> (Outcome, Vec<Step>) {
        let dir = folder("run");
        let mut steps = Vec::new();
        let outcome =
            fetch_and_install(fake, release, &dir, &mut |s| steps.push(s), &AtomicBool::new(cancel));
        assert!(!dir.exists(), "the download folder is removed");
        (outcome, steps)
    }

    #[test]
    fn a_checked_archive_reaches_the_helper() {
        let body = b"archive".to_vec();
        let release = release_for(&body);
        let mut fake = Fake::new(body, Ok(0));
        let (outcome, steps) = go(&mut fake, &release, false);
        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(fake.elevated.len(), 1);
        assert_eq!(fake.elevated[0].file_name().unwrap(), PINNED.archive_name);
        assert_eq!(steps.first(), Some(&Step::Downloading(0)));
        assert!(steps.contains(&Step::Downloading(100)));
        assert_eq!(steps.last(), Some(&Step::WaitingForWindows));
    }

    #[test]
    fn a_damaged_download_never_reaches_the_helper() {
        let release = release_for(b"archive");
        let mut fake = Fake::new(b"archivf".to_vec(), Ok(0));
        assert_eq!(go(&mut fake, &release, false).0, Outcome::ChecksumMismatch);
        assert!(fake.elevated.is_empty());
        let mut longer = Fake::new(b"archive!".to_vec(), Ok(0));
        assert_eq!(go(&mut longer, &release, false).0, Outcome::ChecksumMismatch);
        assert!(longer.elevated.is_empty());
    }

    #[test]
    fn the_pinned_digest_rejects_anything_else() {
        let mut fake = Fake::new(b"not the release".to_vec(), Ok(0));
        assert_eq!(go(&mut fake, &PINNED, false).0, Outcome::ChecksumMismatch);
        assert!(fake.elevated.is_empty());
    }

    #[test]
    fn declining_the_windows_prompt_is_a_cancel() {
        let body = b"archive".to_vec();
        let release = release_for(&body);
        let mut fake = Fake::new(body, Err(io::Error::from_raw_os_error(UAC_CANCELLED)));
        assert_eq!(go(&mut fake, &release, false).0, Outcome::Cancelled);
    }

    #[test]
    fn cancelling_the_download_stops_before_windows() {
        let body = b"archive".to_vec();
        let release = release_for(&body);
        let mut fake = Fake::new(body, Ok(0));
        assert_eq!(go(&mut fake, &release, true).0, Outcome::Cancelled);
        assert!(fake.elevated.is_empty());
    }

    #[test]
    fn network_errors_can_be_retried() {
        let body = b"archive".to_vec();
        let release = release_for(&body);
        let mut fake = Fake::new(body, Ok(0));
        fake.download_error = Some(io::ErrorKind::ConnectionReset);
        let (outcome, _) = go(&mut fake, &release, false);
        assert_eq!(outcome, Outcome::DownloadFailed);
        assert!(outcome.retryable());
    }

    #[test]
    fn the_helper_exit_code_becomes_the_outcome() {
        for outcome in [
            Outcome::AlreadyInstalled,
            Outcome::SignatureInvalid,
            Outcome::UnexpectedPublisher,
            Outcome::ForeignDriver,
            Outcome::DriverRejected,
            Outcome::RestartRequired,
        ] {
            let body = b"archive".to_vec();
            let release = release_for(&body);
            let mut fake = Fake::new(body, Ok(outcome.code()));
            assert_eq!(go(&mut fake, &release, false).0, outcome);
        }
        let body = b"archive".to_vec();
        let release = release_for(&body);
        let mut fake = Fake::new(body, Ok(7));
        assert_eq!(go(&mut fake, &release, false).0, Outcome::Failed);
        let body = b"archive".to_vec();
        let mut fake = Fake::new(body, Err(io::ErrorKind::TimedOut.into()));
        assert_eq!(go(&mut fake, &release, false).0, Outcome::Failed);
    }
}
