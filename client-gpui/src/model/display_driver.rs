//! What the Remote access page shows about the virtual display driver.

use deskpane_host::display_driver::{Detection, Outcome};
use deskpane_i18n as tr;

/// Progress of a "Download and install" the user started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Job {
    #[default]
    Idle,
    Downloading(u8),
    WaitingForWindows,
    Finished(Outcome),
}

impl Job {
    pub fn running(self) -> bool {
        matches!(self, Self::Downloading(_) | Self::WaitingForWindows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub text: String,
    pub warning: bool,
    /// Label of the install button, when installing can help.
    pub install: Option<&'static str>,
    /// The button adds DeskPane's adapter on another program's driver
    /// instead of downloading one.
    pub reuse: bool,
    /// The download can still be cancelled.
    pub cancel: bool,
    /// DeskPane's adapter is installed; its record can be written again if
    /// the service lost it. Changes nothing when the record is intact.
    pub repair: bool,
}

/// The elevated helper a button of the card runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Helper {
    Download,
    Reuse,
    Repair,
}

pub fn outcome_message(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Installed | Outcome::AlreadyInstalled => tr::vd_installed_now(),
        Outcome::RestartRequired => tr::vd_restart_required(),
        Outcome::Cancelled => tr::vd_cancelled(),
        Outcome::DownloadFailed => tr::vd_download_failed(),
        Outcome::ChecksumMismatch => tr::vd_checksum_mismatch(),
        Outcome::SignatureInvalid => tr::vd_signature_invalid(),
        Outcome::UnexpectedPublisher => tr::vd_unexpected_publisher(),
        Outcome::ForeignDriver => tr::vd_local_foreign(),
        Outcome::ServiceRequired => tr::vd_local_service_first(),
        Outcome::DriverRejected => tr::vd_driver_rejected(),
        Outcome::DeviceFailed => tr::vd_device_failed(),
        Outcome::Failed => tr::vd_install_failed(),
        Outcome::Incompatible => tr::vd_incompatible(),
        Outcome::UnsupportedArm64 => tr::vd_unsupported_arm64(),
        Outcome::UnsupportedArchitecture => tr::vd_unsupported_architecture(),
        Outcome::ArchitectureUnknown => tr::vd_architecture_unknown(),
    }
}

/// `support` is whether this computer may get the driver at all; if not, the
/// card only says why, with no button. `service` is whether the system
/// service is installed: only it runs virtual displays, and only its program
/// may run the installation.
pub fn card(detection: Option<Detection>, support: Result<(), Outcome>, service: bool, job: Job) -> Option<Card> {
    let plain = |text: &str, warning| Card {
        text: text.to_owned(),
        warning,
        install: None,
        reuse: false,
        cancel: false,
        repair: false,
    };
    if let Err(outcome) = support {
        return Some(plain(outcome_message(outcome), false));
    }
    match job {
        Job::Downloading(percent) => {
            return Some(Card {
                cancel: true,
                ..plain(&tr::vd_downloading(percent), false)
            });
        }
        Job::WaitingForWindows => return Some(plain(tr::vd_waiting_windows(), false)),
        Job::Finished(Outcome::RestartRequired) => {
            return Some(plain(tr::vd_restart_required(), true));
        }
        _ => {}
    }
    let card = match detection? {
        Detection::Foreign if !service => plain(tr::vd_local_service_first(), false),
        Detection::Foreign => match job {
            Job::Finished(Outcome::Incompatible) => plain(tr::vd_incompatible(), true),
            Job::Finished(outcome) if outcome.retryable() => Card {
                install: Some(tr::vd_retry()),
                reuse: true,
                ..plain(outcome_message(outcome), outcome != Outcome::Cancelled)
            },
            _ => Card {
                install: Some(tr::vd_reuse()),
                reuse: true,
                ..plain(tr::vd_local_foreign(), false)
            },
        },
        Detection::Installed if !service => plain(tr::vd_local_installed(), false),
        Detection::Installed => match job {
            Job::Finished(outcome) if outcome.succeeded() => Card {
                repair: true,
                ..plain(tr::vd_installed_now(), false)
            },
            Job::Finished(outcome) => Card {
                repair: true,
                ..plain(outcome_message(outcome), true)
            },
            _ => Card {
                repair: true,
                ..plain(tr::vd_local_installed(), false)
            },
        },
        Detection::Missing | Detection::Broken if !service => plain(tr::vd_local_service_first(), false),
        detection => {
            let idle = if detection == Detection::Broken {
                plain(tr::vd_local_broken(), true)
            } else {
                plain(tr::vd_local_missing(), false)
            };
            match job {
                Job::Finished(outcome) if outcome.retryable() => Card {
                    install: Some(tr::vd_retry()),
                    ..plain(outcome_message(outcome), outcome != Outcome::Cancelled)
                },
                Job::Finished(outcome) if !outcome.succeeded() => plain(outcome_message(outcome), true),
                _ => Card {
                    install: Some(tr::vd_install()),
                    ..idle
                },
            }
        }
    };
    Some(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_on_arm_and_unknown_processors_get_no_driver_buttons() {
        for outcome in [Outcome::UnsupportedArm64, Outcome::UnsupportedArchitecture, Outcome::ArchitectureUnknown] {
            for detection in [Detection::Missing, Detection::Broken, Detection::Installed, Detection::Foreign] {
                let c = card(Some(detection), Err(outcome), true, Job::Idle).unwrap();
                assert_eq!(c.text, outcome_message(outcome), "{outcome:?} {detection:?}");
                assert!(c.install.is_none() && !c.reuse && !c.repair && !c.cancel, "{outcome:?} {detection:?}");
                assert!(!c.warning);
            }
            // Also before the driver was looked for.
            assert!(card(None, Err(outcome), true, Job::Idle).is_some());
        }
        assert_eq!(outcome_message(Outcome::UnsupportedArm64), tr::vd_unsupported_arm64());
        assert_eq!(outcome_message(Outcome::ArchitectureUnknown), tr::vd_architecture_unknown());
    }

    #[test]
    fn nothing_is_offered_before_detection() {
        assert_eq!(card(None, Ok(()), true, Job::Idle), None);
    }

    #[test]
    fn installing_needs_the_service() {
        let c = card(Some(Detection::Missing), Ok(()), false, Job::Idle).unwrap();
        assert_eq!(c.install, None);
        assert_eq!(c.text, tr::vd_local_service_first());
        let c = card(Some(Detection::Missing), Ok(()), true, Job::Idle).unwrap();
        assert_eq!(c.install, Some(tr::vd_install()));
        assert_eq!(card(Some(Detection::Broken), Ok(()), true, Job::Idle).unwrap().install, Some(tr::vd_install()));
    }

    #[test]
    fn a_foreign_driver_is_offered_for_reuse_never_for_installation() {
        let c = card(Some(Detection::Foreign), Ok(()), true, Job::Idle).unwrap();
        assert_eq!(c.install, Some(tr::vd_reuse()));
        assert!(c.reuse);
        assert_eq!(c.text, tr::vd_local_foreign());
        let c = card(Some(Detection::Foreign), Ok(()), true, Job::Finished(Outcome::Cancelled)).unwrap();
        assert!(c.reuse && c.install == Some(tr::vd_retry()));
        // An incompatible installation is explained and not offered again.
        let c = card(Some(Detection::Foreign), Ok(()), true, Job::Finished(Outcome::Incompatible)).unwrap();
        assert_eq!(c.install, None);
        assert_eq!(c.text, tr::vd_incompatible());
        let c = card(Some(Detection::Foreign), Ok(()), false, Job::Idle).unwrap();
        assert_eq!(c.install, None);
        // Downloading is never offered next to another program's driver.
        for job in [Job::Idle, Job::Finished(Outcome::DownloadFailed)] {
            assert!(card(Some(Detection::Foreign), Ok(()), true, job).unwrap().reuse);
        }
    }

    #[test]
    fn progress_hides_the_button_and_offers_cancel_while_downloading() {
        let c = card(Some(Detection::Missing), Ok(()), true, Job::Downloading(42)).unwrap();
        assert!(c.cancel && c.install.is_none());
        assert!(c.text.contains("42"));
        let c = card(Some(Detection::Missing), Ok(()), true, Job::WaitingForWindows).unwrap();
        assert!(!c.cancel && c.install.is_none());
    }

    #[test]
    fn failures_explain_themselves_and_offer_a_retry() {
        for outcome in [
            Outcome::Cancelled,
            Outcome::DownloadFailed,
            Outcome::ChecksumMismatch,
            Outcome::SignatureInvalid,
            Outcome::UnexpectedPublisher,
            Outcome::DriverRejected,
            Outcome::DeviceFailed,
            Outcome::Failed,
        ] {
            let c = card(Some(Detection::Missing), Ok(()), true, Job::Finished(outcome)).unwrap();
            assert_eq!(c.text, outcome_message(outcome), "{outcome:?}");
            assert_eq!(c.install, Some(tr::vd_retry()), "{outcome:?}");
        }
        // Cancelling is the user's answer, not a warning.
        assert!(!card(Some(Detection::Missing), Ok(()), true, Job::Finished(Outcome::Cancelled)).unwrap().warning);
    }

    #[test]
    fn success_is_confirmed_by_a_new_detection() {
        let c = card(Some(Detection::Installed), Ok(()), true, Job::Finished(Outcome::Installed)).unwrap();
        assert_eq!(c.text, tr::vd_installed_now());
        // The helper reported success, but Windows does not show the adapter.
        let c = card(Some(Detection::Missing), Ok(()), true, Job::Finished(Outcome::Installed)).unwrap();
        assert_eq!(c.install, Some(tr::vd_install()));
        let c = card(Some(Detection::Missing), Ok(()), true, Job::Finished(Outcome::RestartRequired)).unwrap();
        assert_eq!(c.text, tr::vd_restart_required());
        assert_eq!(c.install, None);
    }

    #[test]
    fn an_installed_adapter_can_have_its_record_repaired() {
        let c = card(Some(Detection::Installed), Ok(()), true, Job::Idle).unwrap();
        assert!(c.repair && c.install.is_none());
        assert_eq!(c.text, tr::vd_local_installed());
        // Only the service keeps the record.
        assert!(!card(Some(Detection::Installed), Ok(()), false, Job::Idle).unwrap().repair);
        // A failed repair says why and can be tried again.
        let c = card(Some(Detection::Installed), Ok(()), true, Job::Finished(Outcome::UnexpectedPublisher)).unwrap();
        assert!(c.repair && c.warning);
        assert_eq!(c.text, tr::vd_unexpected_publisher());
        assert!(!card(Some(Detection::Missing), Ok(()), true, Job::Idle).unwrap().repair);
    }
}
