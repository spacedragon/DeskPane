//! Service, session and installer decisions. The snapshot and the requests
//! shared with the application live in `deskpane_host::local`.
#[cfg(windows)]
pub use deskpane_host::local::*;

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
}
