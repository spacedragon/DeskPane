//! Local diagnostics. Only counters, states and session-local indices enter
//! this module. No socket addresses, descriptions, input values or samples.
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Socket {
    pub kind: &'static str,
    pub probes: AtomicU64,
    pub mapped: AtomicU64,
    pub outbound: AtomicU64,
    pub checks: AtomicU64,
    pub on_link: AtomicU64,
    pub responses: AtomicU64,
    #[cfg(test)]
    pub recoverable_errors: AtomicU64,
}

// Count STUN Binding datagrams, not arbitrary UDP or authenticated peers.
// str0m independently parses the packet and validates ICE credentials.
pub(super) fn binding(bytes: &[u8], kind: [u8; 2]) -> bool {
    bytes.len() >= 20 && bytes[..2] == kind && bytes[4..8] == [0x21, 0x12, 0xa4, 0x42]
}

#[derive(Clone, Copy, Default)]
struct SelectedPair {
    family: &'static str,
    remote_public: bool,
    rtt_ms: Option<u64>,
    replies: u64,
    socket: Option<usize>,
}

#[derive(Default)]
pub(super) struct Counts {
    ice: Option<str0m::IceConnectionState>,
    pair: Option<SelectedPair>,
    pub remote_candidates: u64,
    pub ready_ms: Option<u64>,
    pub rtp_bytes: u64,
    pub video: u64,
    pub audio: u64,
    pub dc_messages: u64,
    pub dc_bytes: u64,
    pub input_received: u64,
    pub input_applied: u64,
    // Received VideoPresented messages. A still frame can be confirmed
    // repeatedly, and one report can cover several newly drawn frames.
    pub presentation_reports: u64,
    pub ended: Option<&'static str>,
}

impl Counts {
    pub fn set_ice(&mut self, state: str0m::IceConnectionState) {
        self.ice = Some(state);
        if !state.is_connected() {
            self.pair = None;
        }
    }

    pub fn select(
        &mut self,
        pair: Option<str0m::stats::CandidatePairStats>,
        index: impl FnOnce(std::net::SocketAddr) -> Option<usize>,
    ) {
        // str0m can retain its last send address while disconnected. A
        // later peer sample must not re-advertise it as a working path.
        self.pair = pair
            .filter(|_| self.ice.is_some_and(|s| s.is_connected()))
            .map(|p| SelectedPair {
                family: if p.remote.addr.is_ipv6() {
                    "IPv6"
                } else {
                    "IPv4"
                },
                remote_public: super::ice::public(p.remote.addr.ip()),
                rtt_ms: p.current_round_trip_time.map(|d| d.as_millis() as u64),
                replies: p.responses_received,
                socket: index(p.local.addr),
            });
    }
}

pub(super) struct Stats {
    session: String,
    pub start: Instant,
    pub sockets: Vec<Arc<Socket>>,
    pub counts: Mutex<Counts>,
    last: Mutex<Instant>,
}

impl Stats {
    pub fn new(session: &str, sockets: Vec<Arc<Socket>>) -> Self {
        let start = Instant::now();
        Self {
            session: session.to_owned(),
            start,
            sockets,
            counts: Mutex::default(),
            last: Mutex::new(start),
        }
    }

    pub fn report(&self, reason: &'static str) {
        let mut last = self.last.lock().unwrap();
        if reason == "progress" && last.elapsed() < Duration::from_secs(5) {
            return;
        }
        *last = Instant::now();
        let c = self.counts.lock().unwrap();
        let pair = c.pair.unwrap_or_default();
        let session = self.session.as_str();
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        tracing::info!(target: "deskpane_host::webrtc", session, elapsed_ms, reason=c.ended.unwrap_or(reason),
            ice=?c.ice, pair_selected=c.pair.is_some(), family=pair.family, remote_public=pair.remote_public, rtt_ms=?pair.rtt_ms,
            remote_candidates=c.remote_candidates, selected_replies=pair.replies, socket=?pair.socket, ready_ms=?c.ready_ms, rtp_bytes=c.rtp_bytes,
            h264_frames=c.video, opus_packets=c.audio, dc_messages=c.dc_messages, dc_bytes=c.dc_bytes,
            input_received=c.input_received, input_applied=c.input_applied, presentation_reports=c.presentation_reports,
            "WebRTC session");
        for (index, socket) in self.sockets.iter().enumerate() {
            tracing::info!(target: "deskpane_host::webrtc", session, socket=index, interface=socket.kind,
                stun_probes=socket.probes.load(Relaxed), stun_mapped=socket.mapped.load(Relaxed),
                outbound_checks=socket.outbound.load(Relaxed), checks=socket.checks.load(Relaxed), same_subnet=socket.on_link.load(Relaxed),
                replies=socket.responses.load(Relaxed), "WebRTC ICE");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_expires_and_restarts_without_carrying_pair_stats() {
        use str0m::{
            stats::{CandidatePairStats, CandidateStats},
            IceConnectionState::*,
        };
        let pair = |remote: &str, rtt, replies| CandidatePairStats {
            protocol: str0m::net::Protocol::Udp,
            local: CandidateStats {
                addr: "10.0.0.1:12000".parse().unwrap(),
            },
            remote: CandidateStats {
                addr: remote.parse().unwrap(),
            },
            current_round_trip_time: rtt,
            total_round_trip_time: Duration::ZERO,
            responses_received: replies,
        };
        let mut c = Counts {
            remote_candidates: 4,
            rtp_bytes: 1000,
            ..Counts::default()
        };
        let old = pair(
            "[2606:4700:4700::1111]:12000",
            Some(Duration::from_millis(23)),
            7,
        );
        let snapshot = |c: &Counts| {
            c.pair
                .map(|p| (p.socket, p.family, p.remote_public, p.rtt_ms, p.replies))
        };
        c.set_ice(Connected);
        c.select(Some(old.clone()), |_| Some(2));
        assert_eq!(snapshot(&c), Some((Some(2), "IPv6", true, Some(23), 7)));
        c.select(None, |_| unreachable!());
        assert_eq!(snapshot(&c), None);
        c.select(Some(old.clone()), |_| Some(2));
        c.set_ice(Disconnected);
        assert_eq!(snapshot(&c), None);
        c.select(Some(old), |_| Some(2));
        assert_eq!(snapshot(&c), None);
        c.set_ice(Completed);
        c.select(Some(pair("10.0.0.2:12001", None, 1)), |_| Some(0));
        assert_eq!(snapshot(&c), Some((Some(0), "IPv4", false, None, 1)));
        assert_eq!((c.remote_candidates, c.rtp_bytes), (4, 1000));
    }

    #[test]
    fn count_only_binding_requests_and_responses() {
        let mut packet = [0; 20];
        packet[1] = 1;
        assert!(!binding(&packet, [0, 1]));
        packet[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        assert!(binding(&packet, [0, 1]));
        assert!(!binding(&packet[..19], [0, 1]));
        packet[0] = 1;
        assert!(!binding(&packet, [0, 1]));
        assert!(binding(&packet, [1, 1]));
    }
}
