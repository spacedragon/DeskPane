//! Full ICE adds a public IPv4 mapping on the *same* media socket. Discovery
//! never blocks the LAN answer. ICE credentials and DTLS stay with str0m.
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};
use str0m::Candidate;
use tokio::{net::UdpSocket, time::timeout};

use super::stats::Stats;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum StunLookupOutcome {
    #[default]
    Pending,
    Disabled,
    Resolved,
    Timeout,
    DnsError,
    Empty,
    NoAcceptable,
}

impl StunLookupOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Disabled => "disabled",
            Self::Resolved => "resolved",
            Self::Timeout => "timeout",
            Self::DnsError => "dns_error",
            Self::Empty => "empty",
            Self::NoAcceptable => "no_acceptable",
        }
    }
}

pub(super) const DEFAULT_STUN_HOST: &str = "stun.cloudflare.com";
pub(super) const DEFAULT_STUN_PORT: u16 = 3478;

/// Trusted Host-local STUN configuration from `iroh.json`.
/// Never populated from remote peer messages or session links.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum StunConfig {
    #[default]
    Default,
    Custom { host: String, port: u16 },
    Disabled,
}

impl StunConfig {
    pub(crate) fn mode_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Custom { .. } => "custom",
            Self::Disabled => "off",
        }
    }

    fn endpoint(&self) -> Option<(&str, u16)> {
        match self {
            Self::Default => Some((DEFAULT_STUN_HOST, DEFAULT_STUN_PORT)),
            Self::Custom { host, port } => Some((host.as_str(), *port)),
            Self::Disabled => None,
        }
    }

    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::Default);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("iroh.json stun_server must not be empty".into());
        }
        if trimmed.eq_ignore_ascii_case("off") {
            return Ok(Self::Disabled);
        }
        if trimmed.len() > 265
            || trimmed
                .bytes()
                .any(|b| b.is_ascii_whitespace() || matches!(b, b'@' | b'/' | b'?' | b'#'))
        {
            return Err("iroh.json stun_server must be host[:port], stun:host[:port], or off".into());
        }
        let lowered = trimmed.to_ascii_lowercase();
        let rest = if let Some(stripped) = lowered.strip_prefix("stun:") {
            stripped
        } else if lowered.contains("://")
            || lowered.starts_with("turn:")
            || lowered.starts_with("turns:")
        {
            return Err("iroh.json stun_server only supports stun: UDP servers or off".into());
        } else {
            lowered.as_str()
        };
        if rest.is_empty() || rest.starts_with('[') || rest.matches(':').count() > 1 {
            return Err(
                "iroh.json stun_server must be a DNS hostname or public IPv4 address with optional port"
                    .into(),
            );
        }
        let (host, port) = match rest.split_once(':') {
            Some((h, p)) => {
                let port: u16 = p
                    .parse()
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or_else(|| "iroh.json stun_server port must be 1..=65535".to_string())?;
                (h, port)
            }
            None => (rest, DEFAULT_STUN_PORT),
        };
        if host.is_empty() || host.len() > 253 {
            return Err("iroh.json stun_server host is invalid".into());
        }
        if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            let ip: Ipv4Addr = host
                .parse()
                .map_err(|_| "iroh.json stun_server IPv4 address is invalid".to_string())?;
            if !public(IpAddr::V4(ip)) {
                return Err("iroh.json stun_server IP literal must be a public IPv4 address".into());
            }
        } else {
            let mut last_label = "";
            for label in host.split('.') {
                if label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Err("iroh.json stun_server hostname is invalid".into());
                }
                last_label = label;
            }
            if last_label.bytes().all(|b| b.is_ascii_digit()) {
                return Err("iroh.json stun_server hostname is invalid".into());
            }
        }
        if host == DEFAULT_STUN_HOST && port == DEFAULT_STUN_PORT {
            Ok(Self::Default)
        } else {
            Ok(Self::Custom {
                host: host.to_owned(),
                port,
            })
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StunDiscovery {
    pub outcome: StunLookupOutcome,
    pub elapsed_ms: Option<u64>,
    pub v4_total: u64,
    pub v6_total: u64,
    pub v4_public: u64,
    pub v4_bench: u64,
    pub v4_other: u64,
}

pub(super) fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224.., ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            // Native global unicast only. Exclude special-use, documentation,
            // Teredo and 6to4 prefixes even when attached to a physical NIC.
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

// Never resolve a client-provided hostname or dial private targets from
// signalling. LAN peers are learned from credential-checked inbound packets.
pub(super) fn remote(line: &str, isolated: bool) -> Option<Candidate> {
    let fields: Vec<_> = line.split_ascii_whitespace().take(8).collect();
    let [foundation, "1", proto, priority, address, port, "typ", "host" | "srflx"] =
        fields.as_slice()
    else {
        return None;
    };
    let id = foundation.strip_prefix("candidate:")?;
    if id.is_empty()
        || id.len() > 32
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
        || !proto.eq_ignore_ascii_case("udp")
        || priority.parse::<i32>().ok()? <= 0
        || port.parse::<u16>().ok()? < 1024
    {
        return None;
    }
    let ip: IpAddr = address.parse().ok()?;
    let allowed = if isolated {
        ip == Ipv4Addr::LOCALHOST
    } else {
        public(ip)
    };
    if !allowed {
        return None;
    }
    let c = Candidate::from_sdp_string(&fields.join(" ")).ok()?;
    (c.addr().ip() == ip && c.addr().port() >= 1024).then_some(c)
}

fn classify_server_lookup<I: IntoIterator<Item = SocketAddr>>(
    result: Result<std::io::Result<I>, ()>,
    elapsed_ms: u64,
) -> (Option<SocketAddr>, StunDiscovery) {
    let mut discovery = StunDiscovery {
        elapsed_ms: Some(elapsed_ms),
        ..Default::default()
    };
    let addrs = match result {
        Err(()) => {
            discovery.outcome = StunLookupOutcome::Timeout;
            return (None, discovery);
        }
        Ok(Err(_)) => {
            discovery.outcome = StunLookupOutcome::DnsError;
            return (None, discovery);
        }
        Ok(Ok(addrs)) => addrs,
    };
    let mut selected = None;
    for sa in addrs {
        match sa.ip() {
            IpAddr::V6(_) => discovery.v6_total += 1,
            IpAddr::V4(ip) => {
                discovery.v4_total += 1;
                if public(IpAddr::V4(ip)) {
                    discovery.v4_public += 1;
                    selected.get_or_insert(sa);
                } else if matches!(ip.octets(), [198, 18 | 19, ..]) {
                    discovery.v4_bench += 1;
                } else {
                    discovery.v4_other += 1;
                }
            }
        }
    }
    discovery.outcome = if selected.is_some() {
        StunLookupOutcome::Resolved
    } else if discovery.v4_total == 0 && discovery.v6_total == 0 {
        StunLookupOutcome::Empty
    } else {
        StunLookupOutcome::NoAcceptable
    };
    (selected, discovery)
}

pub(super) async fn server(config: StunConfig) -> (Option<SocketAddr>, StunDiscovery) {
    let Some((host, port)) = config.endpoint() else {
        return (
            None,
            StunDiscovery {
                outcome: StunLookupOutcome::Disabled,
                ..Default::default()
            },
        );
    };
    // Give authenticated on-link checks a head start. The caller cancels
    // this future on LAN success or session shutdown.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let started = Instant::now();
    let result = timeout(Duration::from_secs(2), tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| ());
    classify_server_lookup(result, started.elapsed().as_millis() as u64)
}

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

pub(super) struct Probe {
    server: SocketAddr,
    request: [u8; 20],
    done: bool,
}

impl Probe {
    pub fn new(server: SocketAddr) -> Self {
        let mut request = [0; 20];
        request[1] = 1;
        request[4..8].copy_from_slice(&COOKIE);
        request[8..].copy_from_slice(&rand::random::<[u8; 12]>());
        Self {
            server,
            request,
            done: false,
        }
    }

    pub async fn send(&self, socket: &UdpSocket, stats: &Stats, index: usize) {
        if !self.done && socket.send_to(&self.request, self.server).await.is_ok() {
            stats.sockets[index].probes.fetch_add(1, Relaxed);
        }
    }

    // RFC 8489 Binding success with XOR-MAPPED-ADDRESS, exact transaction
    // and endpoint. A mapping is only a hint, never proof of peer identity.
    pub fn mapped(&mut self, from: SocketAddr, bytes: &[u8]) -> Option<SocketAddr> {
        if self.done
            || from != self.server
            || bytes.len() < 20
            || bytes[..2] != [1, 1]
            || bytes[4..20] != self.request[4..]
            || usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) != bytes.len() - 20
        {
            return None;
        }
        let mut attrs = &bytes[20..];
        let mut mapped = None;
        while !attrs.is_empty() {
            let header = attrs.get(..4)?;
            let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
            let value = attrs.get(4..4 + len)?;
            if header[..2] == [0, 0x20] {
                if len != 8 || value[..2] != [0, 1] || mapped.is_some() {
                    return None;
                }
                let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
                let ip = Ipv4Addr::from(
                    u32::from_be_bytes(value[4..].try_into().ok()?) ^ u32::from_be_bytes(COOKIE),
                );
                if port < 1024 || !public(ip.into()) {
                    return None;
                }
                mapped = Some(SocketAddr::new(ip.into(), port));
            }
            attrs = attrs.get(4 + len.next_multiple_of(4)..)?;
        }
        self.done = mapped.is_some();
        mapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_public_udp_only_and_no_loopback_escape() {
        let candidate = |ip: &str, isolated| {
            remote(
                &format!(
                    "candidate:123 1 udp 1686052607 {ip} 45001 typ srflx raddr 0.0.0.0 rport 0"
                ),
                isolated,
            )
        };
        for ip in [
            "127.0.0.1",
            "192.168.1.2",
            "10.0.0.1",
            "172.31.3.4",
            "169.254.169.254",
            "100.90.1.2",
            "224.0.0.1",
            "255.255.255.255",
            "name.local",
            "::1",
            "::ffff:10.0.0.1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "2002:abcd::1",
        ] {
            assert!(candidate(ip, false).is_none());
        }
        assert!(candidate("127.0.0.1", true).is_some());
        for ip in ["8.8.8.8", "2606:4700:4700::1111"] {
            assert!(candidate(ip, false).is_some());
            assert!(candidate(ip, true).is_none());
        }
        for (protocol, port, kind) in [
            ("tcp", 4000, "host"),
            ("udp", 53, "host"),
            ("udp", 4000, "relay"),
        ] {
            assert!(remote(
                &format!("candidate:1 1 {protocol} 1 8.8.8.8 {port} typ {kind}"),
                false
            )
            .is_none());
        }
    }

    #[tokio::test]
    async fn binding_uses_media_socket_and_accepts_one_matching_ipv4_mapping() {
        let fake = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let media = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = fake.local_addr().unwrap();
        let mut probe = Probe::new(server);
        let stats = Stats::new("test", vec![Default::default()]);
        probe.send(&media, &stats, 0).await;
        let mut buf = [0; 512];
        let (n, source) = fake.recv_from(&mut buf).await.unwrap();
        assert_eq!(source, media.local_addr().unwrap());
        assert_eq!(n, 20);
        assert_eq!(&buf[..8], &[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
        let mut reply = buf[..n].to_vec();
        reply[0] = 1;
        reply[3] = 20;
        reply.extend_from_slice(&[0x80, 0x22, 0, 1, 0, 0, 0, 0, 0, 0x20, 0, 8, 0, 1]);
        reply.extend_from_slice(&(34567u16 ^ 0x2112).to_be_bytes());
        reply.extend_from_slice(&(0x08080808u32 ^ u32::from_be_bytes(COOKIE)).to_be_bytes());
        fake.send_to(&reply, source).await.unwrap();
        let (n, from) = media.recv_from(&mut buf).await.unwrap();
        assert_eq!(probe.mapped(source, &buf[..n]), None);
        for len in 0..n {
            assert!(probe.mapped(from, &buf[..len]).is_none());
        }
        buf[8] ^= 1;
        assert!(probe.mapped(from, &buf[..n]).is_none());
        buf[8] ^= 1;
        assert_eq!(
            probe.mapped(from, &buf[..n]),
            Some("8.8.8.8:34567".parse().unwrap())
        );
        assert!(probe.mapped(from, &buf[..n]).is_none());
    }

    #[test]
    fn stun_lookup_classification_separates_error_empty_unacceptable_and_timeout() {
        let (addr, d) = classify_server_lookup::<Vec<SocketAddr>>(Err(()), 2000);
        assert_eq!(addr, None);
        assert_eq!(d.outcome, StunLookupOutcome::Timeout);
        assert_eq!(d.elapsed_ms, Some(2000));

        let (addr, d) = classify_server_lookup::<Vec<SocketAddr>>(
            Ok(Err(std::io::Error::other("dns failure"))),
            14,
        );
        assert_eq!(addr, None);
        assert_eq!(d.outcome, StunLookupOutcome::DnsError);

        let (addr, d) = classify_server_lookup(Ok(Ok(Vec::<SocketAddr>::new())), 22);
        assert_eq!(addr, None);
        assert_eq!(d.outcome, StunLookupOutcome::Empty);

        let bench_and_v6: Vec<SocketAddr> = vec![
            "198.18.0.15:3478".parse().unwrap(),
            "192.168.1.1:3478".parse().unwrap(),
            "[2606:4700:4700::1111]:3478".parse().unwrap(),
        ];
        let (addr, d) = classify_server_lookup(Ok(Ok(bench_and_v6)), 543);
        assert_eq!(addr, None);
        assert_eq!(d.outcome, StunLookupOutcome::NoAcceptable);
        assert_eq!(
            (d.v4_total, d.v6_total, d.v4_public, d.v4_bench, d.v4_other),
            (2, 1, 0, 1, 1)
        );

        let mixed: Vec<SocketAddr> = vec![
            "198.18.0.15:3478".parse().unwrap(),
            "[2606:4700:4700::1111]:3478".parse().unwrap(),
            "8.8.8.8:3478".parse().unwrap(),
        ];
        let (addr, d) = classify_server_lookup(Ok(Ok(mixed)), 37);
        assert_eq!(addr, Some("8.8.8.8:3478".parse().unwrap()));
        assert_eq!(d.outcome, StunLookupOutcome::Resolved);
        assert_eq!(
            (d.v4_total, d.v6_total, d.v4_public, d.v4_bench, d.v4_other),
            (2, 1, 1, 1, 0)
        );
    }

    #[test]
    fn stun_config_validates_trusted_server_and_off_and_rejects_unsafe_values() {
        assert_eq!(StunConfig::parse(None).unwrap(), StunConfig::Default);
        assert_eq!(
            StunConfig::parse(Some("stun:stun.cloudflare.com:3478")).unwrap(),
            StunConfig::Default
        );
        assert_eq!(StunConfig::parse(Some("off")).unwrap(), StunConfig::Disabled);
        assert_eq!(StunConfig::parse(Some(" OFF ")).unwrap(), StunConfig::Disabled);
        assert_eq!(
            StunConfig::parse(Some("stun:stun.example.org:5349")).unwrap(),
            StunConfig::Custom {
                host: "stun.example.org".into(),
                port: 5349,
            }
        );
        assert_eq!(
            StunConfig::parse(Some("stun.example.org")).unwrap(),
            StunConfig::Custom {
                host: "stun.example.org".into(),
                port: 3478,
            }
        );
        assert_eq!(
            StunConfig::parse(Some("8.8.8.8:19302")).unwrap(),
            StunConfig::Custom {
                host: "8.8.8.8".into(),
                port: 19302,
            }
        );
        for bad in [
            "",
            "   ",
            "turn:turn.example.org:3478",
            "turns:turn.example.org:5349",
            "https://stun.example.org",
            "stun:user@stun.example.org:3478",
            "stun:stun.example.org:0",
            "stun:stun.example.org:70000",
            "stun:stun.example.org/path",
            "stun:127.0.0.1:3478",
            "stun:192.168.1.1:3478",
            "stun:100.64.1.1:3478",
            "stun:198.18.0.15:3478",
            "stun:203.0.113.10:3478",
            "stun:[2606:4700:4700::1111]:3478",
            "stun:-bad.example.org:3478",
            "stun:bad..example.org:3478",
        ] {
            assert!(StunConfig::parse(Some(bad)).is_err(), "expected error for {bad}");
        }
    }
}
