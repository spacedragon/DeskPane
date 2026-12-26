//! Sharing the desktop from the application. The user sets it up once for this
//! computer: KDE then lets DeskPane share without asking. After that a paired
//! device needs nothing else, as on the other systems.
use super::*;
use crate::config::HostState;
use crate::local::{SharingSetup, SystemSharing};
use crate::session::paired;
use deskpane_i18n as tr;
use deskpane_protocol::{Hello, SessionRequest};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// No dialog is expected any more, so the desktop is there soon or never.
const LIMIT: Duration = Duration::from_secs(12);

pub(crate) struct Sharing {
    unavailable: Option<SharingSetup>,
    kde: Arc<Mutex<Option<always::Answer>>>,
    /// One question to KDE at a time, so that no answer is outdated.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// A device asked for the desktop before it was set up.
    wanted: AtomicBool,
    /// KDE allows it, but the last attempt did not work.
    failed: AtomicBool,
    /// The user is setting it up right now, and why that failed the last time.
    busy: AtomicBool,
    problem: Mutex<Option<String>>,
    /// A device was unpaired or remote access was turned off.
    changed: watch::Sender<()>,
    active: Mutex<Option<Arc<Portal>>>,
    /// Replace the real programs. Tests never touch the real desktop.
    #[cfg(test)]
    pub(super) helper: fn() -> Command,
    #[cfg(test)]
    pub(super) ask: fn(&str) -> Command,
    #[cfg(test)]
    pub(super) accept_synthetic_input: bool,
}

impl Sharing {
    pub(super) fn new(unavailable: Option<SharingSetup>) -> Self {
        Self {
            unavailable,
            kde: Arc::default(),
            turn: Arc::default(),
            wanted: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            problem: Mutex::default(),
            changed: watch::channel(()).0,
            active: Mutex::default(),
            #[cfg(test)]
            helper: || Command::new("/nonexistent"),
            #[cfg(test)]
            ask: |_| Command::new("/nonexistent"),
            #[cfg(test)]
            accept_synthetic_input: false,
        }
    }

    fn command(&self, action: &str) -> Command {
        #[cfg(not(test))]
        return always::command(action);
        #[cfg(test)]
        (self.ask)(action)
    }

    /// Reads or changes KDE's permission and remembers the answer. The caller
    /// holds the turn.
    async fn ask_kde(&self, action: &str) -> Result<always::Answer, String> {
        let answer = always::run(self.command(action)).await?;
        *self.kde.lock().unwrap() = Some(answer);
        Ok(answer)
    }

    /// Finds out whether it was set up before.
    pub(super) fn look(&self) {
        if self.unavailable.is_some() {
            return;
        }
        let (command, kde, turn) = (self.command("status"), self.kde.clone(), self.turn.clone());
        tokio::spawn(async move {
            let _turn = turn.lock().await;
            if let Ok(answer) = always::run(command).await {
                *kde.lock().unwrap() = Some(answer);
            }
        });
    }

    pub(super) fn status(&self) -> SystemSharing {
        let setup = self.unavailable.unwrap_or_else(|| match *self.kde.lock().unwrap() {
            None => SharingSetup::Unknown,
            Some(answer) if answer.allowed => SharingSetup::Done,
            Some(always::Answer { identity: always::Identity::Unsupported, .. }) => SharingSetup::OldPortal,
            Some(_) => SharingSetup::Missing,
        });
        SystemSharing {
            setup,
            wanted: self.wanted.load(Relaxed),
            failed: self.failed.load(Relaxed),
            busy: self.busy.load(Relaxed),
            problem: self.problem.lock().unwrap().clone(),
        }
    }

    pub(crate) fn current(&self) -> Option<Arc<Portal>> {
        self.active.lock().unwrap().clone()
    }

    pub(super) fn stop(&self, client: Option<&str>) {
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|p| client.is_none_or(|id| p.client == id)) {
            active.take().unwrap().close();
        }
    }

    /// Requests that have no desktop yet look again whether they may have one.
    /// The caller holds the state lock.
    pub(super) fn withdraw(&self, client: Option<&str>) {
        self.changed.send_replace(());
        self.stop(client);
    }

    async fn open(&self, client: &str) -> Result<Portal, String> {
        #[cfg(not(test))]
        let mut command = helper();
        #[cfg(test)]
        let mut command = (self.helper)();
        command.arg("input");
        #[cfg(not(test))]
        let portal = tokio::time::timeout(LIMIT, Portal::start(command, client, true, false))
            .await
            .map_err(|_| "portal_handshake_timeout")??;
        #[cfg(test)]
        let mut portal = tokio::time::timeout(LIMIT, Portal::start(command, client, true, false))
            .await
            .map_err(|_| "portal_handshake_timeout")??;
        #[cfg(test)]
        if self.accept_synthetic_input {
            portal.input = true;
        }
        // Never half a desktop: KDE has allowed both or neither.
        if portal.input && portal.live() {
            Ok(portal)
        } else {
            portal.close();
            Err("portal_input_missing".into())
        }
    }

    /// Why this connection cannot have the desktop, whatever KDE says.
    pub(crate) fn refusal(&self, hello: &Hello, over_iroh: bool) -> Option<&'static str> {
        if self.unavailable.is_some() {
            Some("deskpane:system_sharing_unsupported")
        } else if !over_iroh {
            Some("deskpane:system_sharing_connection_code")
        } else if hello.session != Some(SessionRequest::Desktop) || !hello.capabilities.video_stream {
            Some("deskpane:network_video_required")
        } else {
            None
        }
    }

    /// Opens the desktop for a paired device. The caller holds the desktop
    /// slot. Never causes a dialog: KDE is asked first whether it needs one.
    pub(crate) async fn request(
        &self,
        runtime: &HostRuntime,
        hello: &Hello,
    ) -> Result<Arc<Portal>, &'static str> {
        const FAILED: &str = "deskpane:system_sharing_failed";
        let may = |state: &mut HostState| {
            if !state.control_enabled {
                Err("host_paused")
            } else {
                paired(state, hello).map(drop).ok_or("deskpane:revoked")
            }
        };
        let mut changed = self.changed.subscribe();
        may(&mut *runtime.state.lock().await)?;
        let opened = async {
            let _turn = self.turn.lock().await;
            match self.ask_kde("status").await {
                Ok(answer) if answer.allowed => (),
                Ok(_) => {
                    self.wanted.store(true, Relaxed);
                    return Err("deskpane:system_sharing_required");
                }
                Err(_) => return Err(FAILED),
            }
            self.open(&hello.client_id).await.map_err(|e| {
                tracing::warn!("the desktop could not be shared: {e}");
                FAILED
            })
        };
        tokio::pin!(opened);
        let portal = loop {
            tokio::select! {
                biased;
                _ = changed.changed() => may(&mut *runtime.state.lock().await)?,
                result = &mut opened => break result,
            }
        };
        if matches!(portal, Err(FAILED)) {
            self.failed.store(true, Relaxed);
        }
        let portal = portal?;
        let mut state = runtime.state.lock().await;
        // Another process may have changed something meanwhile.
        let current = runtime.refresh_state(&mut state).map_err(|_| "deskpane:revoked");
        if let Err(reason) = current.and_then(|()| may(&mut state)) {
            portal.close();
            return Err(reason);
        }
        self.failed.store(false, Relaxed);
        self.wanted.store(false, Relaxed);
        let portal = Arc::new(portal);
        *self.active.lock().unwrap() = Some(portal.clone());
        Ok(portal)
    }

    pub(super) async fn set_up(&self) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        #[cfg(not(test))]
        always::provide_identity();
        // Again from the start, in case something about it was wrong.
        self.ask_kde("deny").await?;
        let answer = self.ask_kde("allow").await?;
        if !answer.allowed {
            return Err(match answer.identity {
                always::Identity::Refused => always::entry_problem(),
                always::Identity::Unsupported => tr::sharing_old_portal().into(),
                _ => tr::kde_permission_failed().into(),
            });
        }
        // Only a desktop that really opens counts as set up. This must not wait
        // until somebody needs it from far away.
        if let Err(e) = self.open("setup").await.map(|portal| portal.close()) {
            tracing::warn!("system sharing does not work: {e}");
            let _ = self.ask_kde("deny").await;
            return Err(match e.as_str() {
                // Python ends without a packet if it cannot import GI.
                "portal_media_preflight_failed"
                | "portal_helper_spawn_failed"
                | "portal_helper_no_packet" => tr::sharing_components(),
                _ => tr::sharing_setup_failed(),
            }
            .into());
        }
        self.failed.store(false, Relaxed);
        self.wanted.store(false, Relaxed);
        Ok(())
    }
}

impl HostRuntime {
    /// Local user only. Lets KDE share this desktop with paired devices without
    /// asking, now and after a restart. Doing it again starts over. Returns at
    /// once, the status tells how it goes.
    pub(crate) async fn set_up_system_sharing(self: Arc<Self>) -> Result<(), String> {
        let sharing = self.system_sharing.as_ref().filter(|s| s.unavailable.is_none());
        let sharing = sharing.ok_or(tr::sharing_setup_failed())?;
        if sharing.busy.swap(true, Relaxed) {
            return Ok(());
        }
        *sharing.problem.lock().unwrap() = None;
        {
            let _state = self.state.lock().await;
            sharing.withdraw(None);
        }
        tokio::spawn(async move {
            let sharing = self.system_sharing.as_ref().unwrap();
            let problem = sharing.set_up().await.err();
            *sharing.problem.lock().unwrap() = problem;
            sharing.busy.store(false, Relaxed);
        });
        Ok(())
    }
}
