//! Sharing the desktop from the application. The user sets it up once for this
//! computer: KDE then lets DeskPane share without asking. After that a paired
//! device needs nothing else, as on the other systems.
use super::*;
use crate::config::HostState;
use crate::local::{SharingSetup, SystemSharing};
use crate::session::paired;
use deskpane_i18n as tr;
use deskpane_protocol::{Hello, SessionRequest};
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

const FAILED: &str = "deskpane:system_sharing_failed";
const REQUIRED: &str = "deskpane:system_sharing_required";
const INTERRUPTED: &str = "deskpane:sharing_incomplete";
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub(crate) struct Sharing {
    unavailable: Option<SharingSetup>,
    kde: Mutex<Option<Result<always::Answer, &'static str>>>,
    // All profiles under a login use the same KDE application permission.
    pub(super) directory: Option<PathBuf>,
    #[cfg(test)]
    _sandbox: tempfile::TempDir,
    /// One question to KDE at a time, so that no answer is outdated.
    turn: tokio::sync::Mutex<()>,
    /// A device asked for the desktop before it was set up.
    wanted: AtomicBool,
    /// KDE allows it, but the last attempt did not work.
    failure: Mutex<Option<&'static str>>,
    retry_revoke: AtomicBool,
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
        #[cfg(test)]
        let sandbox = tempfile::tempdir().unwrap();
        Self {
            #[cfg(not(test))]
            directory: std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local/state/deskpane")),
            #[cfg(test)]
            directory: Some(sandbox.path().to_path_buf()),
            #[cfg(test)]
            _sandbox: sandbox,
            unavailable,
            kde: Mutex::default(),
            turn: Default::default(),
            wanted: AtomicBool::new(false),
            failure: Mutex::default(),
            retry_revoke: AtomicBool::new(false),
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

    pub(super) fn lock(&self, write: bool) -> Result<File, &'static str> {
        let dir = self.directory.as_ref().ok_or(INTERRUPTED)?;
        fs::create_dir_all(dir).map_err(|_| INTERRUPTED)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("sharing.lock"))
            .map_err(|_| INTERRUPTED)?;
        if write {
            file.try_lock()
        } else {
            file.try_lock_shared()
        }
        .map_err(|_| "deskpane:sharing_busy_elsewhere")?;
        Ok(file)
    }

    fn marker(&self) -> Result<PathBuf, &'static str> {
        Ok(self
            .directory
            .as_ref()
            .ok_or(INTERRUPTED)?
            .join("sharing.incomplete"))
    }

    async fn ask_kde(&self, action: &str) -> Result<always::Answer, &'static str> {
        let answer = always::run(self.command(action)).await;
        *self.kde.lock().unwrap() = Some(answer);
        answer
    }

    async fn permission(&self) -> Result<(), &'static str> {
        let marker = self.marker()?;
        if marker.try_exists().map_err(|_| INTERRUPTED)? {
            // Older interrupted setups have an empty marker. All markers block access.
            if fs::read(marker).is_ok_and(|contents| contents == b"revoke") {
                self.retry_revoke.store(true, Relaxed);
            }
            return Err(INTERRUPTED);
        }
        let answer = self.ask_kde("status").await?;
        match answer.identity {
            always::Identity::Unsupported => return Err("deskpane:sharing_old_portal"),
            always::Identity::Refused => return Err("deskpane:sharing_identity_error"),
            always::Identity::Unknown => return Err("deskpane:sharing_portal_error"),
            always::Identity::Registered => (),
        }
        if self.marker()?.try_exists().map_err(|_| INTERRUPTED)? {
            return Err(INTERRUPTED);
        }
        if !answer.allowed {
            return Err(REQUIRED);
        }
        Ok(())
    }

    pub(super) async fn refresh(&self) {
        let _turn = self.turn.lock().await;
        let mut result = self.permission().await;
        if let (
            Err("deskpane:sharing_timeout"
                | "deskpane:sharing_portal_error"
                | "deskpane:sharing_components"),
            Some(portal),
        ) = (result, self.current())
        {
            // Ignore a single failed lookup, but never inject while unsure.
            portal.routes.lock().unwrap().input_paused = true;
            tokio::time::sleep(Duration::from_millis(250)).await;
            result = self.permission().await;
            if result.is_ok() {
                portal.routes.lock().unwrap().input_paused = false;
            }
        }
        if let Err(reason) = result {
            self.stop(None);
            if reason != REQUIRED {
                *self.kde.lock().unwrap() = Some(Err(reason));
            }
        }
    }

    pub(super) fn look(self: &Arc<Self>) {
        if self.unavailable.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(sharing) = weak.upgrade() {
                sharing.refresh().await;
                drop(sharing);
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
    }

    pub(super) fn status(&self) -> SystemSharing {
        let mut problem = self.problem.lock().unwrap().clone();
        let failed = self.failure.lock().unwrap().is_some();
        let setup = self
            .unavailable
            .unwrap_or_else(|| match *self.kde.lock().unwrap() {
                None => SharingSetup::Unknown,
                Some(Err("deskpane:sharing_old_portal"))
                | Some(Ok(always::Answer {
                    identity: always::Identity::Unsupported,
                    ..
                })) => SharingSetup::OldPortal,
                Some(Err(reason)) => {
                    problem.get_or_insert_with(|| tr::peer_message(reason).into());
                    SharingSetup::Missing
                }
                Some(Ok(answer))
                    if answer.allowed
                        && answer.identity == always::Identity::Registered
                        && !failed
                        && !self.busy.load(Relaxed) =>
                {
                    SharingSetup::Done
                }
                Some(_) => SharingSetup::Missing,
            });
        SystemSharing {
            setup,
            wanted: self.wanted.load(Relaxed),
            failed,
            retry_revoke: self.retry_revoke.load(Relaxed),
            busy: self.busy.load(Relaxed),
            problem,
        }
    }

    pub(crate) fn current(&self) -> Option<Arc<Portal>> {
        self.active.lock().unwrap().clone()
    }

    pub(super) fn stop(&self, client: Option<&str>) {
        let mut active = self.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|p| client.is_none_or(|id| p.client == id))
        {
            active.take().unwrap().close();
        }
    }

    /// Requests that have no desktop yet look again whether they may have one.
    /// The caller holds the state lock.
    pub(super) fn withdraw(&self, client: Option<&str>) {
        self.changed.send_replace(());
        self.stop(client);
    }

    async fn open(&self, client: &str, audio: bool) -> Result<Portal, String> {
        match self.launch(client, audio).await {
            // An unavailable audio plugin must not prevent a silent desktop.
            Err(e) if audio && e == "portal_media_preflight_failed" => self.launch(client, false).await,
            result => result,
        }
    }

    async fn launch(&self, client: &str, audio: bool) -> Result<Portal, String> {
        #[cfg(not(test))]
        let mut command = helper();
        #[cfg(test)]
        let mut command = (self.helper)();
        command.args(["input", "system"]);
        if audio {
            command.arg("audio");
        }
        let consent = Consent::System {
            probe: client == "setup",
        };
        let (portal, _) = Portal::launch(command, client, true, audio, consent).await?;
        #[cfg(test)]
        let mut portal = portal;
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
        } else if !matches!(hello.session, None | Some(SessionRequest::Desktop))
            || !hello.capabilities.video_stream
        {
            Some("deskpane:network_video_required")
        } else {
            None
        }
    }

    /// Opens the desktop for a paired device. The caller holds the desktop
    /// slot. Automatic reconnects have no explicit session, so both paths
    /// must verify permission before asking the portal to start.
    pub(crate) async fn request(
        &self,
        runtime: &HostRuntime,
        hello: &Hello,
    ) -> Result<Arc<Portal>, &'static str> {
        let may = |state: &mut HostState| {
            if !state.control_enabled {
                Err("host_paused")
            } else {
                paired(state, hello).map(drop).ok_or("deskpane:revoked")
            }
        };
        let mut changed = self.changed.subscribe();
        let audio = {
            let mut state = runtime.state.lock().await;
            may(&mut state)?;
            let guest_audio = runtime.pairing_codes.lock().unwrap().host
                .guest(crate::short_id::key(&hello.client_id)).map(|guest| guest.audio);
            hello.capabilities.audio_stream && guest_audio.unwrap_or_else(||
                runtime.temporary.lock().unwrap().allows_audio(&state, hello))
        };
        let opened = async {
            let turn = self.turn.lock().await;
            let lock = self.lock(false)?;
            if self.busy.load(Relaxed) {
                return Err("deskpane:sharing_busy_elsewhere");
            }
            if let Some(reason) = *self.failure.lock().unwrap() {
                return Err(reason);
            }
            if let Err(reason) = self.permission().await {
                if reason == REQUIRED {
                    self.wanted.store(true, Relaxed);
                } else {
                    *self.kde.lock().unwrap() = Some(Err(reason));
                }
                return Err(reason);
            }
            let portal = self.open(&hello.client_id, audio).await.map_err(|e| {
                tracing::warn!("the desktop could not be shared: {e}");
                let why = open_error(&e);
                *self.failure.lock().unwrap() = Some(why);
                *self.problem.lock().unwrap() = Some(tr::peer_message(why).into());
                why
            })?;
            if let Err(reason) = self.permission().await {
                portal.close();
                return Err(reason);
            }
            Ok((portal, turn, lock))
        };
        tokio::pin!(opened);
        let portal = loop {
            tokio::select! {
                biased;
                _ = changed.changed() => may(&mut *runtime.state.lock().await)?,
                result = &mut opened => break result,
            }
        };
        let (portal, _turn, _lock) = portal?;
        // Another process may have changed something meanwhile.
        let current = runtime
            .refresh_state().await
            .map_err(|_| "deskpane:revoked");
        let mut state = runtime.state.lock().await;
        if let Err(reason) = current.and_then(|()| may(&mut state)) {
            portal.close();
            return Err(reason);
        }
        *self.failure.lock().unwrap() = None;
        self.wanted.store(false, Relaxed);
        let portal = Arc::new(portal);
        *self.active.lock().unwrap() = Some(portal.clone());
        Ok(portal)
    }

    async fn change(&self, grant: bool) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        let message = |id: &'static str| tr::peer_message(id).to_owned();
        let _lock = self.lock(true).map_err(message)?;
        let marker = self.marker().map_err(message)?;
        // The marker must outlive the process if it exits during any write or probe.
        let directory = File::open(marker.parent().unwrap()).map_err(|_| message(INTERRUPTED))?;
        File::options()
            .create(true)
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&marker)
            .and_then(|mut f| {
                f.write_all(if grant { b"setup" } else { b"revoke" })?;
                f.sync_all()
            })
            .and_then(|()| directory.sync_all())
            .map_err(|_| message(INTERRUPTED))?;
        self.stop(None);
        #[cfg(not(test))]
        always::provide_identity();
        let result = async {
            self.ask_kde("deny").await.map_err(message)?;
            if !grant {
                return Ok(());
            }
            let answer = self.ask_kde("allow").await.map_err(message)?;
            match answer.identity {
                always::Identity::Registered if answer.allowed => (),
                always::Identity::Refused => return Err(always::entry_problem()),
                always::Identity::Unsupported => return Err(tr::sharing_old_portal().into()),
                _ => return Err(tr::kde_permission_failed().into()),
            }
            self.open("setup", false)
                .await
                .map_err(|e| {
                    let why = open_error(&e);
                    *self.failure.lock().unwrap() = Some(why);
                    message(why)
                })?
                .close();
            Ok(())
        }
        .await;
        if let Err(reason) = result {
            if grant && self.ask_kde("deny").await.is_err() {
                return Err(message(INTERRUPTED));
            }
            return Err(reason);
        }
        fs::remove_file(marker)
            .and_then(|()| directory.sync_all())
            .map_err(|_| message(INTERRUPTED))?;
        *self.failure.lock().unwrap() = None;
        self.wanted.store(false, Relaxed);
        Ok(())
    }

    pub(super) async fn set_up(&self) -> Result<(), String> {
        self.change(true).await
    }
}

fn open_error(e: &str) -> &'static str {
    match e {
        "portal_media_preflight_failed"
        | "portal_helper_spawn_failed"
        | "portal_helper_no_packet" => "deskpane:sharing_components",
        "portal_handshake_timeout" => "deskpane:sharing_timeout",
        "portal_no_frame" => "deskpane:sharing_no_frame",
        "portal_input_missing" => "deskpane:sharing_setup_failed",
        _ => FAILED,
    }
}

impl HostRuntime {
    pub(crate) async fn set_up_system_sharing(self: Arc<Self>) -> Result<(), String> {
        self.change_sharing(true).await
    }

    pub(crate) async fn change_sharing(self: Arc<Self>, grant: bool) -> Result<(), String> {
        let sharing = self
            .system_sharing
            .as_ref()
            .filter(|s| s.unavailable.is_none());
        let sharing = sharing.ok_or(tr::sharing_setup_failed())?;
        if sharing.busy.swap(true, Relaxed) {
            return Ok(());
        }
        *sharing.problem.lock().unwrap() = None;
        *sharing.failure.lock().unwrap() = None;
        let mut changed = {
            let _state = self.state.lock().await;
            sharing.withdraw(None);
            sharing.changed.subscribe()
        };
        tokio::spawn(async move {
            let sharing = self.system_sharing.as_ref().unwrap();
            let change = async {
                if grant {
                    sharing.set_up().await
                } else {
                    sharing.change(false).await
                }
            };
            let problem = tokio::select! {
                biased;
                _ = changed.changed(), if grant => Some(tr::sharing_incomplete().into()),
                result = change => result.err(),
            };
            if problem.is_some() {
                sharing.failure.lock().unwrap().get_or_insert(INTERRUPTED);
            }
            sharing
                .retry_revoke
                .store(!grant && problem.is_some(), Relaxed);
            *sharing.problem.lock().unwrap() = problem;
            sharing.busy.store(false, Relaxed);
        });
        Ok(())
    }
}
