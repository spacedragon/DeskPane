//! Loopback relay for short number tests. Closing stdin shuts it down.
use iroh_relay::server::{RelayConfig, Server, ServerConfig};

#[tokio::main]
async fn main() {
    let mut relay = RelayConfig::new(([127, 0, 0, 1], 0));
    relay.key_cache_capacity = Some(128);
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = Server::spawn(config).await.unwrap();
    println!("{}", server.http_addr().unwrap().port());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let _ = server.shutdown().await;
}
