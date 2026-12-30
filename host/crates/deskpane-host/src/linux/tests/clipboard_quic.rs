//! A real loopback Host on a second, private Wayland compositor. Only the
//! portal consent, lock state and video source are synthetic. The pipe to
//! the driver carries test instructions, never clipboard protocol frames.
use super::*;
use crate::iroh_server::IrohServer;
use crate::session::HostControlCommand;
use std::io::{self, BufRead, Write};

fn reply(line: &str) {
    println!("\nfixture {line}");
    io::stdout().flush().unwrap();
}

async fn listen(rt: Arc<HostRuntime>) -> IrohServer {
    let server = IrohServer::start_with_options(rt, 0, true)
        .await
        .unwrap()
        .unwrap();
    assert!(server
        .bound_sockets()
        .iter()
        .all(|addr| addr.ip().is_loopback()));
    let ticket = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = server.status();
            assert!(!status.mdns && status.relay_url.is_none());
            if let Some(ticket) = status.ticket {
                break ticket;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    reply(&format!("iroh:{ticket}"));
    server
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "only as the child of the isolated Linux QUIC test"]
async fn isolated_quic_host() {
    assert!(deskpane_iroh::loopback_only());
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").as_deref(),
        Ok("wayland-host-test")
    );
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let runtime = || {
        HostRuntime::new(
            store.clone(),
            store.load_state().unwrap(),
            create_default_backend(false),
            None,
        )
    };
    let pairing = Arc::new(runtime());
    let initial = listen(pairing.clone()).await;
    let identity = store.load_or_generate_tls("Test").unwrap();
    let tls = crate::server::start_tls_server("127.0.0.1:0", &identity, pairing.clone()).await.unwrap();
    reply(&pairing.create_code(deskpane_code::Purpose::LongTerm, false).await.unwrap());
    reply(&tls.local_addr.port().to_string());
    let mut commands = io::stdin().lock().lines().map(Result::unwrap);
    let paired = commands.next();
    tls.shutdown().await;
    if paired.is_none() {
        initial.shutdown().await;
        for device in store.load_state().unwrap().paired_clients {
            assert!(pairing.revoke_client(&device.client_id).await.unwrap());
        }
        assert!(store.load_state().unwrap().paired_clients.is_empty());
        return;
    }
    assert!(paired.as_deref() == Some("paired"));
    let device = pairing.state.lock().await.paired_clients[0].clone();
    initial.shutdown().await;
    let id = &device.client_id;
    assert!(pairing
        .set_clipboard_enabled(id, &device.auth_token, true)
        .await
        .unwrap());
    let mut peer = clipboard::Clipboard::open().unwrap();
    let mut changes = peer.subscribe();
    let observer = clipboard::Clipboard::open().unwrap();
    loop {
        // A one-shot share closes on disconnect. Reopen with the same
        // persisted credentials and a new synthetic local share.
        let mut rt = runtime();
        let mut cmd = helper();
        cmd.env_clear()
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("PATH", "/usr/bin")
            .arg("synthetic");
        let mut portal = Portal::start(cmd, id, true, false).await.unwrap();
        portal.input = true;
        portal.routes.lock().unwrap().ordinary = Some(true);
        let share = Arc::new(portal.with_clipboard(true));
        assert!(share.clipboard_supported() && share.clipboard_image_supported());
        assert!(share.image_route().is_none());
        assert!(share.image_selection().is_none());
        assert!(share.subscribe_clipboard_image_changes().is_none());
        rt.install_share(share.clone());
        let rt = Arc::new(rt);
        let server = listen(rt.clone()).await;
        loop {
            // Unwinding the driver closes stdin. Use the explicit revoke
            // path even when no final command can arrive.
            let command = commands.next().unwrap_or_else(|| "revoke".into());
            match command.as_str() {
                "active" | "inactive" | "withdraw" | "restore" | "disconnect" | "pause"
                | "resume" | "block" | "allow" | "blocked" => {
                    // The global Linux policy switch closes the one-shot share.
                    // Drive the session command itself to keep the same QUIC
                    // connection for the two real ControlState messages.
                    if matches!(command.as_str(), "pause" | "resume") {
                        let _state = rt.state.lock().await;
                        if command == "pause" { rt.revoke_text_control(); }
                        rt.control_tx
                            .send(HostControlCommand::SetControlEnabled(command == "resume"))
                            .unwrap();
                    }
                    let authorized =
                        matches!(command.as_str(), "active" | "resume" | "restore" | "allow");
                    if matches!(command.as_str(), "block" | "allow") {
                        rt.set_clipboard_allowed(authorized).await.unwrap();
                    }
                    if matches!(command.as_str(), "withdraw" | "restore") {
                        assert!(rt
                            .set_clipboard_enabled(id, &device.auth_token, authorized)
                            .await
                            .unwrap());
                    }
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while if command == "disconnect" {
                            share.live()
                        } else {
                            let routes = share.routes.lock().unwrap();
                            routes.clipboard.is_some() != authorized
                                || (command == "blocked" && routes.video.is_none())
                        } {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("share did not reach requested state");
                    if matches!(command.as_str(), "withdraw" | "restore") {
                        let saved = store.load_state().unwrap();
                        assert!(saved.control_enabled && share.live());
                        assert_eq!(saved.paired_clients.len(), 1);
                        assert_eq!(saved.paired_clients[0].clipboard_enabled, authorized);
                    }
                    if matches!(command.as_str(), "block" | "allow" | "blocked") {
                        let saved = store.load_state().unwrap();
                        assert!(saved.control_enabled && share.live());
                        assert_eq!(saved.paired_clients.len(), 1);
                        assert!(saved.paired_clients[0].clipboard_enabled);
                        assert_eq!(saved.clipboard_blocked, !authorized);
                    }
                    if command == "disconnect" {
                        assert!(peer.write("private after disconnect"));
                        server.shutdown().await;
                        break;
                    }
                }
                "saved-block" | "saved-allow" => {
                    // A second HostRuntime writes both changes before this
                    // session refreshes the on-disk policy once.
                    let allowed = command == "saved-allow";
                    let other = runtime();
                    other.set_clipboard_allowed(allowed).await.unwrap();
                    let saved = store.load_state().unwrap();
                    assert_eq!(saved.clipboard_blocked, !allowed);
                    assert!(saved.control_enabled && saved.paired_clients[0].clipboard_enabled);
                    if allowed {
                        rt.refresh_state().await.unwrap();
                    }
                }
                "revoke" => {
                    assert!(rt.revoke_client(id).await.unwrap());
                    assert!(!share.live());
                    assert!(store.load_state().unwrap().paired_clients.is_empty());
                    server.shutdown().await;
                    reply("revoked");
                    return;
                }
                "escaped overflow" => {
                    let oversized = "\u{1}".repeat(22_000);
                    assert!(peer.write(&oversized));
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while share.get_clipboard_text().unwrap().as_ref() != Some(&oversized) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("Host failed to read the expanded frame fixture");
                }
                "stop-video" => {
                    let route = share.image_route().unwrap();
                    let id = share.routes.lock().unwrap().video.as_ref().unwrap().0;
                    VideoStreamProducerHandle::stop(&Producer((*share).clone(), id));
                    assert!(!route.load(std::sync::atomic::Ordering::Acquire));
                    assert!(share.image_route().is_none() && share.image_selection().is_none());
                }
                "clear" => {
                    drop(peer);
                    peer = clipboard::Clipboard::open().unwrap();
                    changes = peer.subscribe();
                }
                "lock" | "unlock" => {
                    let state = if command == "lock" { b'1' } else { b'0' };
                    share
                        .routes
                        .lock()
                        .unwrap()
                        .deliver(b'L', 0, vec![state], (0, 0), 0);
                }
                _ if command.starts_with("png ")
                    || command.starts_with("pixels ")
                    || command.starts_with("verify ") =>
                {
                    use crate::clipboard_image::{ClipboardImage, EncodedImage};
                    let mut seed = command.split_once(' ').unwrap().1.parse::<u32>().unwrap();
                    let rgba = (0..384 * 192 * 4)
                        .map(|_| {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            (seed >> 24) as u8
                        })
                        .collect();
                    let pixels = ClipboardImage::new(384, 192, rgba).unwrap();
                    if command.starts_with("png ") {
                        let image = EncodedImage::encode(&pixels).unwrap();
                        peer.write_png(&image, peer.count()).unwrap();
                    } else {
                        let peer = if command.starts_with("verify ") {
                            &observer
                        } else {
                            &peer
                        };
                        tokio::time::timeout(Duration::from_secs(3), async {
                            loop {
                                if let Ok(Some(bytes)) = peer.png() {
                                    if ClipboardImage::from_png(&bytes).unwrap() == pixels {
                                        break;
                                    }
                                }
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        })
                        .await
                        .unwrap();
                    }
                }
                "quiet" => {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(150), changes.recv())
                            .await
                            .is_err()
                    );
                }
                _ if command.starts_with("expect ") => {
                    let text = tokio::time::timeout(Duration::from_secs(3), changes.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(text == command[7..], "unexpected native selection");
                }
                _ => assert!(peer.write(command.strip_prefix("copy ").unwrap())),
            }
            reply("ok");
        }
    }
}

#[tokio::test]
#[ignore = "only on the private bus before any desktop starts"]
async fn isolated_no_display_portal() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(std::env::var_os("DISPLAY").is_none());
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    let mut cmd = helper();
    cmd.env_clear().env("PATH", "/usr/bin").arg("synthetic");
    let mut portal = Portal::start(cmd, "fixture", true, false).await.unwrap();
    portal.input = true;
    let portal = portal.with_clipboard(true);
    assert!(portal.desktop_control_supported());
    assert!(!portal.clipboard_image_supported());
    assert!(portal.subscribe_clipboard_image_changes().is_none());
    portal.close();
}
