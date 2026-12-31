//! Local diagnostics. Only counters, states and session-local indices enter
//! this module. No socket addresses, descriptions, input values or samples.
use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RouteSlot {
    #[default]
    Empty,
    Pending,
    Ready(deskpane_iroh::UdpRouteCheck),
    Unavailable,
}

impl RouteSlot {
    pub fn ready(self) -> Option<deskpane_iroh::UdpRouteCheck> {
        match self {
            Self::Ready(check) => Some(check),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct SocketRoutes {
    pub stun: RouteSlot,
    pub remote: RouteSlot,
}

impl SocketRoutes {
    pub fn reserve(&mut self, is_stun: bool) -> bool {
        let slot = if is_stun {
            &mut self.stun
        } else {
            &mut self.remote
        };
        if matches!(slot, RouteSlot::Empty) {
            *slot = RouteSlot::Pending;
            true
        } else {
            false
        }
    }

    pub fn publish(&mut self, is_stun: bool, result: Option<deskpane_iroh::UdpRouteCheck>) {
        let slot = if is_stun {
            &mut self.stun
        } else {
            &mut self.remote
        };
        *slot = match result {
            Some(check) => RouteSlot::Ready(check),
            None => RouteSlot::Unavailable,
        };
    }
}

#[derive(Default)]
pub(super) struct Socket {
    pub kind: &'static str,
    pub family: &'static str,
    pub probes: AtomicU64,
    pub mapped: AtomicU64,
    pub outbound: AtomicU64,
    pub outbound_fail: AtomicU64,
    pub checks: AtomicU64,
    pub on_link: AtomicU64,
    pub inbound_responses: AtomicU64,
    pub inbound_other: AtomicU64,
    pub dropped_source: AtomicU64,
    pub forwarded: AtomicU64,
    pub responses: AtomicU64,
    pub recoverable_errors: AtomicU64,
    pub routes: Mutex<SocketRoutes>,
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
    last_pair: Option<(Option<usize>, &'static str, bool)>,
    pub pair_changes: u64,
    pub stun_mode: Option<&'static str>,
    pub stun: super::ice::StunDiscovery,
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
        if let Some(selected) = self.pair {
            let key = (selected.socket, selected.family, selected.remote_public);
            if let Some(previous) = self.last_pair {
                if previous != key {
                    self.pair_changes += 1;
                }
            }
            self.last_pair = Some(key);
        }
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
            ice=?c.ice, pair_selected=c.pair.is_some(), pair_changes=c.pair_changes, family=pair.family, remote_public=pair.remote_public, rtt_ms=?pair.rtt_ms,
            remote_candidates=c.remote_candidates, selected_replies=pair.replies, socket=?pair.socket, ready_ms=?c.ready_ms, rtp_bytes=c.rtp_bytes,
            h264_frames=c.video, opus_packets=c.audio, dc_messages=c.dc_messages, dc_bytes=c.dc_bytes,
            input_received=c.input_received, input_applied=c.input_applied, presentation_reports=c.presentation_reports,
            stun_mode=c.stun_mode.unwrap_or("default"), stun_outcome=c.stun.outcome.as_str(), stun_ms=?c.stun.elapsed_ms, stun_v4=c.stun.v4_total, stun_v6=c.stun.v6_total,
            stun_v4_public=c.stun.v4_public, stun_v4_bench=c.stun.v4_bench, stun_v4_other=c.stun.v4_other,
            "WebRTC session");
        for (index, socket) in self.sockets.iter().enumerate() {
            tracing::info!(target: "deskpane_host::webrtc", session, socket=index, interface=socket.kind, family=socket.family,
                stun_probes=socket.probes.load(Relaxed), stun_mapped=socket.mapped.load(Relaxed),
                outbound_checks=socket.outbound.load(Relaxed), outbound_fail=socket.outbound_fail.load(Relaxed),
                checks=socket.checks.load(Relaxed), same_subnet=socket.on_link.load(Relaxed),
                inbound_responses=socket.inbound_responses.load(Relaxed), inbound_other=socket.inbound_other.load(Relaxed),
                dropped_source=socket.dropped_source.load(Relaxed), forwarded=socket.forwarded.load(Relaxed),
                replies=socket.responses.load(Relaxed), recv_errors=socket.recoverable_errors.load(Relaxed), "WebRTC ICE");
            let (stun_route, remote_route) = {
                let routes = socket.routes.lock().unwrap();
                (routes.stun.ready(), routes.remote.ready())
            };
            for (target_kind, check) in [("stun", stun_route), ("remote", remote_route)] {
                let Some(r) = check else { continue };
                tracing::info!(target: "deskpane_host::webrtc", session, socket=index, interface=socket.kind, family=socket.family,
                    target_kind, sys_ok=r.sys_ok, sys_if_kind=r.sys_if_kind, sys_same_if=r.sys_same_if,
                    sys_same_src=r.sys_same_src, sys_on_link=r.sys_on_link, src_ok=r.src_ok, src_if_kind=r.src_if_kind,
                    src_same_if=r.src_same_if, src_matches_sys_if=r.src_matches_sys_if,
                    unbound_connect_ok=r.unbound_connect_ok, unbound_connect_same_src=r.unbound_connect_same_src,
                    bound_connect_ok=r.bound_connect_ok, weak_host_send=?r.weak_host_send, weak_host_recv=?r.weak_host_recv,
                    "WebRTC route");
            }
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
        assert_eq!(c.pair_changes, 1);
        c.select(Some(pair("10.0.0.2:12001", Some(Duration::from_millis(5)), 2)), |_| Some(0));
        assert_eq!(c.pair_changes, 1);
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
