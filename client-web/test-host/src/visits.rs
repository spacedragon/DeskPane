//! A real paired peer for taking the simulated desktop from a browser.
//! The test HTTP server serves the same signed record as the directory.
use deskpane_code::{Number, Purpose};
use deskpane_host::{config::PairedClient, iroh_server::IrohServer, session::HostRuntime};
use deskpane_host_core::{directory::Reporter, Time};
use deskpane_iroh::{
    device_id, iroh::endpoint::presets, Endpoint, EndpointAddr, RelayMode, SecretKey,
};
use deskpane_protocol::{code::Kind, read_message, Capabilities, Hello, MessageBody, WireMessage};
use serde_json::{json, Value};
use std::path::Path;

pub struct Peer {
    identity: SecretKey,
    token: String,
    endpoint: Option<Endpoint>,
}

impl Peer {
    pub fn new() -> Self {
        Self {
            identity: SecretKey::generate(),
            token: SecretKey::generate().public().to_string(),
            endpoint: None,
        }
    }

    pub fn pairing(&self) -> PairedClient {
        PairedClient {
            kind: Kind::App,
            client_id: device_id(self.identity.public()),
            client_name: "Test app".into(),
            auth_token: self.token.clone(),
            clipboard_enabled: false,
            terminal_enabled: false,
            file_transfer_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            paired_at_unix: 0,
        }
    }

    pub async fn command(
        &mut self,
        command: &str,
        arg: &str,
        rt: &HostRuntime,
        server: &IrohServer,
        path: &Path,
    ) -> Value {
        match command {
            "record" => {
                let relay = server
                    .status()
                    .relay_url
                    .unwrap()
                    .replacen("http:", "https:", 1);
                let key = deskpane_iroh::load_secret(&path.join("host_iroh.key")).unwrap();
                let mut reporter = Reporter::default();
                let now = Time {
                    mono_ms: 0,
                    unix_ms: super::now_us() / 1000,
                };
                reporter.observe(now, Some(&relay), false);
                let body = reporter.poll(now, &key, true, true).unwrap().body;
                serde_json::from_slice(&body).unwrap()
            }
            "code" => {
                let purpose = if arg == "long" {
                    Purpose::LongTerm
                } else {
                    Purpose::Temporary
                };
                json!(rt.create_code(purpose, false).await.map(|c| c.to_string()))
            }
            "fixture" => {
                let fault = match arg {
                    "finish" => Some("finish"),
                    "result" => Some("result"),
                    "retry_busy" => Some("retry_busy"),
                    "taken_over" => Some("taken_over"),
                    "revoked" => Some("revoked"),
                    _ => None,
                };
                json!(rt.browser_fixture(Number::canonical("482913053").unwrap(), fault))
            }
            "take" => json!(self.take(server).await),
            "release" => {
                self.endpoint.take().unwrap().close().await;
                Value::Null
            }
            _ => panic!("unknown fixture command"),
        }
    }

    async fn take(&mut self, server: &IrohServer) -> bool {
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(self.identity.clone())
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let socket = server
            .bound_sockets()
            .into_iter()
            .find(|a| a.is_ipv4())
            .unwrap();
        let addr =
            EndpointAddr::new(server.status().endpoint_id.parse().unwrap()).with_ip_addr(socket);
        let conn = ep.connect(addr, deskpane_iroh::ALPN).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let mut hello = json!(WireMessage::v1(MessageBody::Hello(Hello {
            client_id: device_id(ep.id()),
            client_name: "Test app".into(),
            auth_token: self.token.clone(),
            capabilities: Capabilities::default(),
            session: None,
        })));
        hello["payload"]["capabilities"]["guest_takeover"] = true.into();
        hello["payload"]["take_over"] = true.into();
        let bytes = serde_json::to_vec(&hello).unwrap();
        tx.write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .unwrap();
        tx.write_all(&bytes).await.unwrap();
        let reply = read_message(&mut rx).await.unwrap().unwrap();
        if !matches!(reply.body, MessageBody::Welcome(_)) {
            return false;
        }
        self.endpoint = Some(ep);
        tokio::spawn(async move {
            // Like the app, send heartbeats while holding an idle desktop.
            // Drain replies without cancelling a partially read frame.
            let send = async {
                let mut beat = tokio::time::interval(std::time::Duration::from_secs(1));
                for seq in 1.. {
                    beat.tick().await;
                    let ping = WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
                        seq,
                        sent_at_ms: super::now_us() / 1000,
                    }));
                    if deskpane_protocol::write_message(&mut tx, &ping).await.is_err() {
                        break;
                    }
                }
            };
            let receive = async { while let Ok(Some(_)) = read_message(&mut rx).await {} };
            tokio::select! {
                _ = send => {}
                _ = receive => {}
            }
            drop(conn);
        });
        true
    }
}
