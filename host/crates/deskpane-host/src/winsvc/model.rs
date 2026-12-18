//! Service, session and installer decisions. The snapshot and the requests
//! shared with the application live in `crate::local`.
#[cfg(windows)]
pub use crate::local::*;

// Ignore only session zero and listener entries (which have no user).
// A disconnected interactive session can still contribute to the mix.
pub fn sole_audio_session(id: u32, sessions: impl Iterator<Item = (u32, bool)>) -> bool {
    let mut found = false;
    for (session, active) in sessions {
        if session == 0 {
            continue;
        }
        if session != id || !active {
            return false;
        }
        found = true;
    }
    found
}

pub fn pin_audio_logon(initial: &mut Option<(i32, u32)>, user: (i32, u32)) -> bool {
    *initial.get_or_insert(user) == user
}

#[test]
fn audio_excludes_disconnected_users_and_cannot_adopt_a_new_logon() {
    let allowed = |list: &[(u32, bool)]| sole_audio_session(4, list.iter().copied());
    assert!(allowed(&[(0, false), (4, true)]));
    assert!(!allowed(&[]));
    assert!(!allowed(&[(4, false)]));
    assert!(!allowed(&[(4, true), (5, false)]));
    assert!(!allowed(&[(4, true), (5, true)]));
    let mut user = None;
    assert!(pin_audio_logon(&mut user, (0, 10)));
    assert!(pin_audio_logon(&mut user, (0, 10)));
    assert!(!pin_audio_logon(&mut user, (0, 11)));
    assert!(pin_audio_logon(&mut None, (0, 11))); // fresh agent
}

pub fn valid_audio_source(session: u32, active: u32, child: u32, peer: u32, alive: bool) -> bool {
    session != 0 && session != u32::MAX && session == active && child != 0 && child == peer && alive
}

#[test]
fn only_the_live_console_probe_can_publish_audio() {
    assert!(valid_audio_source(4, 4, 123, 123, true));
    for (session, active, child, peer, alive) in [
        (0, 0, 123, 123, true),
        (u32::MAX, u32::MAX, 123, 123, true),
        (4, 5, 123, 123, true),
        (4, 4, 123, 124, true),
        (4, 4, 0, 0, true),
        (4, 4, 123, 123, false),
    ] {
        assert!(!valid_audio_source(session, active, child, peer, alive));
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Keep,
    Retire,
    Spawn(u32),
}

pub fn reconcile(
    console: u32,
    agent: Option<u32>,
    exited: bool,
    logon_changed: bool,
    stopping: bool,
) -> Action {
    let desired = (!stopping && console != 0 && console != u32::MAX).then_some(console);
    if agent.is_some() && (exited || logon_changed || agent != desired) {
        Action::Retire
    } else if let (None, Some(id)) = (agent, desired) {
        Action::Spawn(id)
    } else {
        Action::Keep
    }
}

/// Only unwind resources this invocation created. Never remove a binary if
/// the SCM entry could still refer to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Files,
    Service,
    Firewall,
    Start,
}

pub fn install<E>(mut run: impl FnMut(Step, bool) -> Result<(), E>) -> Result<(), E> {
    let steps = [Step::Files, Step::Service, Step::Firewall, Step::Start];
    for (i, &step) in steps.iter().enumerate() {
        if let Err(mut error) = run(step, false) {
            for &done in steps[..i].iter().rev() {
                if let Err(rollback) = run(done, true) {
                    error = rollback;
                    if done == Step::Service {
                        break;
                    }
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Updating an installed service. Every step can be undone, so that a failed
/// update leaves the previous program running.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UpgradeStep {
    /// Copy the new program beside the installed one.
    Stage,
    Stop,
    /// End the trays and applications that run from the installation.
    Close,
    /// Put the new program in place and keep the previous programs aside.
    Swap,
    Start,
    /// The agent of the console session answers.
    Ready,
}

pub fn upgrade<E>(mut run: impl FnMut(UpgradeStep, bool) -> Result<(), E>) -> Result<(), E> {
    use UpgradeStep::*;
    let steps = [Stage, Stop, Close, Swap, Start, Ready];
    for (i, &step) in steps.iter().enumerate() {
        if let Err(mut error) = run(step, false) {
            for &done in steps[..i].iter().rev() {
                if let Err(rollback) = run(done, true) {
                    error = rollback;
                    // Never swap programs under a service that still runs.
                    if done == Start {
                        break;
                    }
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Whether DeskPane itself put `name` into the installation directory.
/// Anything else was left there by hand and is never deleted.
pub fn installed_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if matches!(name.as_str(), "deskpane.exe" | "deskpane-gpui.exe" | "state") {
        return true;
    }
    // Programs staged or kept aside by an update: "<program>.<uuid>.new|old".
    let Some(rest) = name.strip_suffix(".new").or_else(|| name.strip_suffix(".old")) else {
        return false;
    };
    rest.rsplit_once('.').is_some_and(|(program, id)| {
        matches!(program, "deskpane.exe" | "deskpane-gpui.exe") && uuid::Uuid::parse_str(id).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_changes_and_transient_detach() {
        assert_eq!(reconcile(0, None, false, false, false), Action::Keep);
        assert_eq!(reconcile(u32::MAX, None, false, false, false), Action::Keep);
        assert_eq!(reconcile(9, None, false, false, false), Action::Spawn(9));
        assert_eq!(reconcile(9, Some(9), false, false, false), Action::Keep);
        for (console, exited, changed, stop) in [
            (11, false, false, false),
            (u32::MAX, false, false, false),
            (9, true, false, false),
            (9, false, true, false),
            (9, false, false, true),
        ] {
            assert_eq!(
                reconcile(console, Some(9), exited, changed, stop),
                Action::Retire
            );
        }
        assert_eq!(reconcile(9, None, false, false, true), Action::Keep);
    }

    #[test]
    fn rollback_only_owned_resources_in_reverse_order() {
        use Step::*;
        for (failed, expected) in [
            (Files, vec![]),
            (Service, vec![Files]),
            (Firewall, vec![Service, Files]),
            (Start, vec![Firewall, Service, Files]),
        ] {
            let mut rollback = vec![];
            let result = install(|step, undo| {
                if undo {
                    rollback.push(step);
                }
                if step == failed {
                    Err(())
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            assert_eq!(rollback, expected);
        }
        assert!(install(|step, undo| {
            assert_ne!((step, undo), (Files, true));
            if (step, undo) == (Start, false) || (step, undo) == (Service, true) {
                Err(())
            } else {
                Ok(())
            }
        })
        .is_err());
    }

    #[test]
    fn a_failed_upgrade_restores_the_previous_program() {
        use UpgradeStep::*;
        for (failed, expected) in [
            (Stage, vec![]),
            (Stop, vec![Stage]),
            (Close, vec![Stop, Stage]),
            (Swap, vec![Close, Stop, Stage]),
            (Start, vec![Swap, Close, Stop, Stage]),
            (Ready, vec![Start, Swap, Close, Stop, Stage]),
        ] {
            let mut rollback = vec![];
            let result = upgrade(|step, undo| {
                if undo {
                    rollback.push(step);
                }
                if (step, undo) == (failed, false) {
                    Err(())
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            assert_eq!(rollback, expected);
        }
        // A service that cannot be stopped again keeps the new program.
        let mut rollback = vec![];
        let result = upgrade(|step, undo| {
            if undo {
                rollback.push(step);
            }
            if (step, undo) == (Ready, false) || (step, undo) == (Start, true) {
                Err(())
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(rollback, vec![Start]);
        assert!(upgrade(|_, undo| if undo { Err(()) } else { Ok::<(), ()>(()) }).is_ok());
    }

    #[test]
    fn only_files_of_deskpane_are_removed() {
        for name in [
            "deskpane.exe",
            "DeskPane.EXE",
            "deskpane-gpui.exe",
            "state",
            "deskpane.exe.0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11.new",
            "deskpane-gpui.exe.0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11.old",
        ] {
            assert!(installed_file(name), "{name}");
        }
        // What was found on a computer after hand-made updates.
        for name in [
            "deskpane.exe.9b6b756.previous",
            "deskpane.exe.pre-9b6b756.bak",
            "deskpane.exe.9b6b756.log",
            "deskpane.109.rollback",
            "deskpane.exe.9b6b756.new",
            "notes.txt.0f7c4a52-8a6e-4f0e-9d55-5b8f8f4b2a11.old",
            "state.old",
        ] {
            assert!(!installed_file(name), "{name}");
        }
    }
}
