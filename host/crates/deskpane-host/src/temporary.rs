//! A session for one browser without pairing. The local user copies a key, the
//! first browser that redeems it gets the desktop, and nothing of it is saved.
//!
//! The browser is known by the key pair of its iroh connection, which it makes
//! up for this one session. A copied token or a second use of the key is
//! therefore worthless. Terminals, files, clipboard and gamepad stay off.
use std::{sync::Arc, time::Duration};

use deskpane_protocol::{session_key::Secret, PairResponse};
use rand::Rng;
use tokio::time::Instant;

use crate::{
    config::PairedClient,
    pairing::{generate_auth_token, CODE_TTL},
    session::HostRuntime,
};

/// How long the browser may be gone, for example while a phone changes the
/// network. The page itself gives up a little earlier.
pub const RECONNECT: Duration = Duration::from_secs(180);
pub const INVALID: &str = "session_key_invalid_or_expired";

#[derive(Default)]
pub(crate) struct Temporary {
    offer: Option<(Secret, Instant, bool)>,
    /// The key of the current session and who redeemed it.
    spent: Option<(Secret, String)>,
    // This applies to the single redeemed session, never a pending offer or a pairing.
    #[cfg(target_os = "linux")]
    system_audio: bool,
}

impl Temporary {
    pub(crate) fn withdraw(&mut self) {
        self.offer = None;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn allows_audio(
        &self,
        state: &crate::config::HostState,
        hello: &deskpane_protocol::Hello,
    ) -> bool {
        // Called after authentication under the state lock. A paired identity
        // with the same name, or an older token after a new offer, is not enough.
        self.system_audio && self.spent.as_ref().is_some_and(|(_, id)| id == &hello.client_id)
            && state.temporary.iter().any(|c| {
            c.client_id == hello.client_id && c.auth_token == hello.auth_token
        })
    }

    /// Validity of a key that nobody has redeemed yet.
    pub(crate) fn remaining_secs(&self) -> u64 {
        self.offer.as_ref().map_or(0, |(_, until, _)| {
            until.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000) as u64
        })
    }
}

impl HostRuntime {
    fn accepts_sessions(&self, control_enabled: bool) -> bool {
        control_enabled && self.service_gate.as_ref().is_none_or(|gate| *gate.borrow())
    }

    /// Only a local action calls this. A new key replaces an unused one, but
    /// not the session that is already open. `None` while access is off.
    pub async fn offer_session(&self) -> Option<Secret> {
        self.offer_session_with_audio(false).await
    }

    pub(crate) async fn offer_session_with_audio(&self, audio: bool) -> Option<Secret> {
        let state = self.state.lock().await;
        if !self.accepts_sessions(state.control_enabled) {
            return None;
        }
        let secret = Secret::new(rand::rngs::OsRng.gen());
        self.temporary.lock().unwrap().offer = Some((secret.clone(), Instant::now() + CODE_TTL, audio));
        Some(secret)
    }

    /// `client_id` must be the proven identity of the connection. Redeeming ends
    /// an earlier temporary session, so a reloaded page never blocks itself.
    pub(crate) async fn redeem_session(
        self: &Arc<Self>,
        client_id: &str,
        client_name: &str,
        secret: &Secret,
    ) -> Result<PairResponse, &'static str> {
        // Everything below is one step under this lock, so of two browsers with
        // the same key only one gets in.
        let mut state = self.state.lock().await;
        if !self.accepts_sessions(state.control_enabled) {
            return Err(INVALID);
        }
        // A temporary identity must never share device-scoped grants or
        // preferences with an already paired client.
        let key = crate::short_id::key(client_id);
        let reserved = {
            let codes = self.codes();
            codes.guests.contains(&key) || codes.writing == Some(key)
                || codes.checking.contains(&key) || codes.removing.iter().any(|(_, id)| id == client_id)
        };
        if reserved || state.paired_clients.iter().any(|c| c.client_id == client_id) {
            return Err(INVALID);
        }
        let response = |token: &str| PairResponse {
            approved: true,
            host_id: state.host_id.clone(),
            host_name: state.host_name.clone(),
            auth_token: Some(token.into()),
            reason: None,
            physical_interfaces: None,
        };
        {
            let mut keys = self.temporary.lock().unwrap();
            // The answer may have been lost on the way to the same browser.
            if keys.spent.as_ref().is_some_and(|(used, id)| used.matches(secret) && id == client_id) {
                let open = state.temporary.iter().find(|c| c.client_id == client_id);
                return open.map(|c| response(&c.auth_token)).ok_or(INVALID);
            }
            let (_, until, _audio) = keys.offer.take_if(|(offer, ..)| offer.matches(secret)).ok_or(INVALID)?;
            if Instant::now() >= until {
                return Err(INVALID);
            }
            #[cfg(target_os = "linux")]
            {
                keys.system_audio = _audio;
            }
            keys.spent = Some((secret.clone(), client_id.into()));
        }
        let token = generate_auth_token();
        let answer = response(&token);
        let mut next = state.clone();
        next.temporary.retain(|c| self.codes().guests.contains(&crate::short_id::key(&c.client_id)));
        next.temporary.push(PairedClient {
            kind: deskpane_protocol::code::Kind::Browser,
            client_id: client_id.into(),
            client_name: client_name.into(),
            auth_token: token.clone(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 0,
        });
        self.adopt(&mut state, next);
        drop(state);
        self.end_when_gone(client_id.into(), token);
        tracing::info!("opened a temporary session");
        Ok(answer)
    }

    fn end_when_gone(self: &Arc<Self>, id: String, token: String) {
        let host = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut seen = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(host) = host.upgrade() else { return };
                if host.active_session_client_id.lock().await.as_deref() == Some(&id) {
                    seen = Instant::now();
                }
                if !host.state.lock().await.temporary.iter().any(|c| c.auth_token == token) {
                    return;
                }
                if seen.elapsed() >= RECONNECT {
                    host.end_session(Some(&id)).await;
                    return;
                }
            }
        });
    }

    /// Ends the temporary session of this client, or any. It cannot come back.
    pub async fn end_session(&self, client_id: Option<&str>) {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        next.temporary.retain(|c| client_id.is_some_and(|id| c.client_id != id));
        if next.temporary.len() != state.temporary.len() {
            self.adopt(&mut state, next);
            tracing::info!("ended a temporary session");
        }
    }

    /// Takes back a key that nobody has redeemed. An open session stays.
    pub fn withdraw_session_key(&self) {
        self.temporary.lock().unwrap().withdraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::HostStore, desktop::mock::MockDesktopBackend, session::paired};
    use deskpane_protocol::{Hello, SessionRequest};

    struct Host {
        runtime: Arc<HostRuntime>,
        dir: tempfile::TempDir,
    }

    fn host() -> Host {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        Host { runtime: Arc::new(HostRuntime::new(store, state, desktop, None)), dir }
    }

    impl Host {
        async fn redeem(&self, id: &str, secret: &Secret) -> Result<Hello, &'static str> {
            let reply = self.runtime.redeem_session(id, "Browser", secret).await?;
            Ok(Hello {
                client_id: id.into(),
                client_name: "Browser".into(),
                auth_token: reply.auth_token.unwrap(),
                capabilities: Default::default(),
                session: Some(SessionRequest::Desktop),
            })
        }

        async fn accepts(&self, hello: &Hello) -> bool {
            self.runtime.refresh_state().await.unwrap();
            paired(&mut *self.runtime.state.lock().await, hello).is_some()
        }
    }

    #[tokio::test]
    async fn a_key_opens_one_session_for_one_browser() {
        let host = host();
        let secret = host.runtime.offer_session().await.unwrap();
        assert_eq!(host.redeem("iroh:a", &Secret::new([0; 16])).await.unwrap_err(), INVALID);
        let first = host.redeem("iroh:a", &secret).await.expect("a wrong key does not spend the right one");
        assert!(host.accepts(&first).await);
        assert_eq!(host.redeem("iroh:b", &secret).await.unwrap_err(), INVALID);
        let stolen = Hello { client_id: "iroh:b".into(), ..first.clone() };
        assert!(!host.accepts(&stolen).await, "the token belongs to one browser");
        let again = host.redeem("iroh:a", &secret).await.expect("the first answer may be lost");
        assert_eq!(again.auth_token, first.auth_token);
        host.runtime.end_session(Some("iroh:a")).await;
        assert!(!host.accepts(&first).await);
        assert_eq!(host.redeem("iroh:a", &secret).await.unwrap_err(), INVALID);
    }

    #[tokio::test]
    async fn a_guest_never_shares_an_identity_with_a_pairing() {
        let host = host();
        let secret = host.runtime.offer_session().await.unwrap();
        let hello = host.redeem("iroh:a", &secret).await.unwrap();
        host.runtime.adopt_for_test(|state| {
            let mut device = state.temporary[0].clone();
            device.auth_token = "different".into();
            device.terminal_enabled = true;
            device.file_transfer_enabled = true;
            state.paired_clients.push(device);
        }).await;
        let mut state = host.runtime.state.lock().await;
        assert!(state.temporary.is_empty());
        assert!(paired(&mut state, &hello).is_none());
        drop(state);
        let next = host.runtime.offer_session().await.unwrap();
        assert_eq!(host.redeem("iroh:a", &next).await.unwrap_err(), INVALID);
        assert!(host.redeem("iroh:b", &next).await.is_ok());
    }

    #[tokio::test]
    async fn only_one_of_many_browsers_at_once_gets_in() {
        let host = Arc::new(host());
        let secret = host.runtime.offer_session().await.unwrap();
        let tries: Vec<_> = (0..16)
            .map(|i| {
                let (host, secret) = (host.clone(), secret.clone());
                tokio::spawn(async move { host.redeem(&format!("iroh:{i}"), &secret).await.is_ok() })
            })
            .collect();
        let mut opened = 0;
        for attempt in tries {
            opened += usize::from(attempt.await.unwrap());
        }
        assert_eq!(opened, 1);
        assert_eq!(host.runtime.state.lock().await.temporary.len(), 1);
    }

    #[tokio::test]
    async fn nothing_is_saved_and_only_the_desktop_is_open() {
        let host = host();
        let secret = host.runtime.offer_session().await.unwrap();
        let hello = host.redeem("iroh:a", &secret).await.unwrap();
        host.runtime.change_state(None, |state| {
            state.selected_display_id = Some("other".into());
            Some(())
        }).await.unwrap();
        assert!(host.accepts(&hello).await, "saving something else keeps the session");
        for entry in std::fs::read_dir(host.dir.path()).unwrap() {
            let text = String::from_utf8_lossy(&std::fs::read(entry.unwrap().path()).unwrap()).into_owned();
            assert!(!text.contains(&hello.auth_token) && !text.contains("iroh:a"));
        }
        assert!(host.runtime.authorize_terminal(&hello).await.is_err());
        assert!(host.runtime.authorize_file_transfer(&hello).await.is_err());
        assert_eq!(host.runtime.file_clipboard_generation(&hello).await, 0);
        assert_eq!(host.runtime.image_clipboard_generation(&hello).await, 0);
        assert!(!host.runtime.set_clipboard_enabled("iroh:a", &hello.auth_token, true).await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn unused_keys_and_abandoned_sessions_expire() {
        let host = Arc::new(host());
        let late = host.runtime.offer_session().await.unwrap();
        tokio::time::advance(CODE_TTL).await;
        assert_eq!(host.runtime.temporary.lock().unwrap().remaining_secs(), 0);
        assert_eq!(host.redeem("iroh:a", &late).await.unwrap_err(), INVALID);

        let secret = host.runtime.offer_session().await.unwrap();
        let hello = host.redeem("iroh:a", &secret).await.unwrap();
        // The state refresh waits for a real disk thread. A blocking task
        // keeps Tokio from advancing the expiry timer during that wait.
        let accepts = || async {
            let host = host.clone();
            let hello = hello.clone();
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(host.accepts(&hello))
            }).await.unwrap()
        };
        *host.runtime.active_session_client_id.lock().await = Some("iroh:a".into());
        tokio::time::sleep(RECONNECT * 3).await;
        assert!(accepts().await, "a session in use has no time limit");
        *host.runtime.active_session_client_id.lock().await = None;
        tokio::time::sleep(RECONNECT - Duration::from_secs(5)).await;
        assert!(accepts().await, "it can reconnect for a while");
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(!accepts().await);
    }

    #[tokio::test]
    async fn the_local_user_can_take_everything_back() {
        let host = host();
        let old = host.runtime.offer_session().await.unwrap();
        let secret = host.runtime.offer_session().await.unwrap();
        assert_eq!(host.redeem("iroh:a", &old).await.unwrap_err(), INVALID, "a new key replaces it");
        let hello = host.redeem("iroh:a", &secret).await.unwrap();
        let unused = host.runtime.offer_session().await.unwrap();
        assert!(host.accepts(&hello).await);
        let mut events = host.runtime.control_tx.subscribe();
        host.runtime.withdraw_session_key();
        assert!(host.accepts(&hello).await);
        host.runtime.end_session(None).await;
        assert!(!host.accepts(&hello).await);
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(event,
            crate::session::HostControlCommand::RevokeClient(id) if id == "iroh:a")));
        assert_eq!(host.redeem("iroh:b", &unused).await.unwrap_err(), INVALID);

        let secret = host.runtime.offer_session().await.unwrap();
        let hello = host.redeem("iroh:c", &secret).await.unwrap();
        let unused = host.runtime.offer_session().await.unwrap();
        host.runtime.set_control_enabled(false).await.unwrap();
        assert!(host.runtime.offer_session().await.is_none());
        host.runtime.set_control_enabled(true).await.unwrap();
        assert!(!host.accepts(&hello).await, "pausing remote access ends the session for good");
        assert_eq!(host.redeem("iroh:d", &unused).await.unwrap_err(), INVALID);
    }

    #[tokio::test]
    async fn a_new_key_moves_the_session_to_another_browser() {
        let host = host();
        let first = host.runtime.offer_session().await.unwrap();
        let first = host.redeem("iroh:a", &first).await.unwrap();
        let second = host.runtime.offer_session().await.unwrap();
        let second = host.redeem("iroh:b", &second).await.unwrap();
        assert!(!host.accepts(&first).await);
        assert!(host.accepts(&second).await);
    }
}
