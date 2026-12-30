//! Opt-in two-machine test over a trusted LAN. The remote Host runs under a
//! non-root Linux test account, with Python 3.11 or later and a reviewed build at
//! ~/.cache/deskpane-linux-target/debug/deskpane-host. Set DESKPANE_QUIC_SSH to an
//! SSH alias with a verified host key and DESKPANE_QUIC_HOST_SHA256 to the SHA-256
//! of that build, then run only this test:
//! cargo test --locked --test terminal linux_quic::direct_echo_resume_and_revoke -- --ignored --exact

use super::{InputRejected, Tab};
#[path = "../support/exchange.rs"]
mod exchange;
use deskpane_gpui::transport::{
    BoxFuture, ConnectedTransport, DeskPaneTransport, HostTransport,
    IrohTransport, TerminalClientEvent, TransportError, TransportTarget,
};
use deskpane_iroh::{Connection, approval, device_id, load_secret, parse_ticket};
use deskpane_protocol::ErrorCode;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

// Observe the actual selected path and interrupt just this connection. All
// pairing, terminal I/O and reconnects still use the production transport.
struct Direct {
    transport: DeskPaneTransport,
    last: Mutex<Option<Connection>>,
}

impl HostTransport for Direct {
    fn name(&self) -> &'static str {
        self.transport.name()
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let connected = self.transport.connect(target).await?;
            let conn = connected.iroh_connection.as_ref().expect("QUIC required");
            assert!(approval::direct(conn).is_some_and(|addr| !addr.ip().is_loopback()));
            *self.last.lock().unwrap() = Some(conn.clone());
            Ok(connected)
        })
    }
}

struct Console {
    ssh: Child,
    output: BufReader<ChildStdout>,
}

impl Console {
    fn start(alias: &str) -> Self {
        assert!(!alias.is_empty() && !alias.starts_with('-'));
        assert!(
            alias
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        );
        let script = include_str!("echo_host.py").replace('\'', "'\\''");
        let mut ssh = Command::new("ssh")
            .args([
                "-T",
                "-x",
                "-a",
                "-oBatchMode=yes",
                "-oStrictHostKeyChecking=yes",
                "-oClearAllForwardings=yes",
                "-oControlPath=none",
                "-oConnectTimeout=10",
                "-oServerAliveInterval=10",
                "-oServerAliveCountMax=2",
                alias,
            ])
            .arg(format!(
                "exec env -i HOME=\"$HOME\" /usr/bin/python3 -ISu -c '{script}'"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(ssh.stdout.take().unwrap());
        Self { ssh, output }
    }

    fn exchange(&mut self, request: &str) -> String {
        writeln!(self.ssh.stdin.as_mut().unwrap(), "{request}").unwrap();
        let mut response = String::new();
        assert!(
            self.output.read_line(&mut response).unwrap() > 0,
            "SSH fixture closed unexpectedly"
        );
        response
    }

    fn step(&mut self, name: &str) {
        assert!(self.exchange(name).trim() == "ok");
        eprintln!("QUIC fixture confirmed {name}");
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.ssh.stdin.take();
        let _ = self.ssh.wait();
    }
}

async fn refused(tab: &mut Tab, expected: ErrorCode) {
    loop {
        match tab.next().await {
            TerminalClientEvent::Connecting | TerminalClientEvent::Output { .. } => continue,
            TerminalClientEvent::Disconnected {
                code, retryable, ..
            } => {
                assert_eq!(code, Some(expected));
                assert!(!retryable);
                return;
            }
            _ => panic!("expected a final terminal refusal"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a trusted SSH alias and reviewed Linux Host binary"]
async fn direct_echo_resume_and_revoke() {
    let alias = std::env::var("DESKPANE_QUIC_SSH").expect("set the test SSH alias");
    let digest = std::env::var("DESKPANE_QUIC_HOST_SHA256").expect("pin a reviewed Host build");
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("client.key");
    let client = device_id(load_secret(&key).unwrap().public());
    let transport = Arc::new(Direct {
        transport: DeskPaneTransport(IrohTransport::new(key)),
        last: Mutex::new(None),
    });
    let mut console = Console::start(&alias);
    let ready = console.exchange(&format!("{client} {digest}"));
    let fields: Vec<_> = ready.split_whitespace().collect();
    let [pin, ticket, code] = fields[..] else {
        panic!("invalid test banner")
    };
    let addr = parse_ticket(ticket).expect("invalid test ticket");
    assert!(addr.id.to_string() == pin && addr.relay_urls().next().is_none());
    let address = format!("iroh:{ticket}");
    let record = exchange::pair(transport.transport.0.clone(), "Mac-Echo",
        deskpane_gpui::transport::code::Way::Nearby(address), code.into()).await;
    assert_eq!(record.cert_fingerprint, pin);
    let open = || Tab::new(record.clone(), &client, transport.clone());
    console.step("paired");
    let mut tab = open();
    assert!(!tab.ready().await);
    tab.until_text("DP-READY").await;
    tab.run("FIRST");
    tab.until_text("DP-ONE").await;
    console.step("attached");
    let session = tab.session_id.clone();
    transport
        .last
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .close(0u32.into(), b"test disconnect");
    loop {
        match tab.next().await {
            TerminalClientEvent::Output { .. } => continue,
            TerminalClientEvent::Disconnected {
                retryable: true,
                code: None,
                ..
            } => break,
            _ => panic!("expected a recoverable QUIC interruption"),
        }
    }
    console.step("detached");
    assert_eq!(
        tab.connection.send_input(b"FIRST\r"),
        Err(InputRejected::NotConnected)
    );
    tab.resume();
    assert!(tab.ready().await && session == tab.session_id);
    tab.run("SECOND");
    tab.until_text("DP-TWO").await;
    console.step("attached");
    console.step("revoke");
    refused(&mut tab, ErrorCode::Unauthorized).await;
    tab.resume();
    refused(&mut tab, ErrorCode::Unauthorized).await;
    refused(&mut open(), ErrorCode::Unauthorized).await;
    assert!(console.exchange("finish").trim() == "clean");
    assert!(console.ssh.wait().unwrap().success());
}
