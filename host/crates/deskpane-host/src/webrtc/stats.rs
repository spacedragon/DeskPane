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
}

// Count STUN Binding datagrams, not arbitrary UDP or authenticated peers.
// str0m independently parses the packet and validates ICE credentials.
pub(super) fn binding(bytes: &[u8], kind: [u8; 2]) -> bool {
    bytes.len() >= 20 && bytes[..2] == kind && bytes[4..8] == [0x21, 0x12, 0xa4, 0x42]
}

#[derive(Default)]
pub(super) struct Counts {
    pub ice: Option<str0m::IceConnectionState>,
    pub family: &'static str,
    pub remote_public: bool,
    pub rtt_ms: Option<u64>,
    pub remote_candidates: u64,
    pub replies: u64,
    pub selected: Option<usize>,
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
        let session = self.session.as_str();
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        tracing::info!(target: "deskpane_host::webrtc", session, elapsed_ms, reason=c.ended.unwrap_or(reason),
            ice=?c.ice, family=c.family, remote_public=c.remote_public, rtt_ms=?c.rtt_ms,
            remote_candidates=c.remote_candidates, selected_replies=c.replies, socket=?c.selected, ready_ms=?c.ready_ms, rtp_bytes=c.rtp_bytes,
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
