//! Platform-neutral admission rules for Annex-B access units. These mirror
//! `NetworkVideoSource.swift`: nothing is decoded until a random access point,
//! and one lost unit makes every dependent unit unusable.

use deskpane_protocol::VideoCodec;

/// Frame tag bits shared with the media reader.
const USE_LTR: u64 = 1 << 61;
const MARK_LTR: u64 = 1 << 62;

pub fn nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            let code = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((code, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends = starts.iter().skip(1).map(|s| s.0).chain([data.len()]);
    starts
        .iter()
        .zip(ends)
        .filter(|(s, end)| s.1 < *end)
        .map(|(s, end)| &data[s.1..end])
        .collect()
}

pub fn is_random_access(codec: VideoCodec, data: &[u8]) -> bool {
    nalus(data).iter().any(|n| match codec {
        VideoCodec::Hevc => (19..=21).contains(&((n[0] >> 1) & 63)),
        VideoCodec::H264 => n[0] & 31 == 5,
        // AV1 has no Annex-B form and no Host sends it.
        VideoCodec::Av1 => false,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Decode,
    /// Decode with a fresh decoder. The epoch or codec changed.
    Restart,
    Drop(&'static str),
}

/// Decides whether one access unit may enter the decoder.
#[derive(Debug)]
pub struct Gate {
    codec: VideoCodec,
    epoch: Option<u64>,
    /// The epoch or codec changed and no unit has been admitted since.
    restart: bool,
    needs_idr: bool,
    has_ltr: bool,
}

impl Gate {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            epoch: None,
            restart: true,
            needs_idr: true,
            has_ltr: false,
        }
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn admit(&mut self, codec: VideoCodec, tag: u64, idr: bool, data: &[u8]) -> Admission {
        let epoch = Some((tag >> 16) & 0xff_ffff);
        if epoch != self.epoch || codec != self.codec {
            self.epoch = epoch;
            self.codec = codec;
            self.restart = true;
            self.fail();
        }
        if idr {
            self.has_ltr = false;
        }
        if tag & USE_LTR != 0 && !self.has_ltr {
            self.fail();
            return Admission::Drop("missing_reference");
        }
        if self.needs_idr && !(idr && is_random_access(codec, data)) {
            return Admission::Drop("waiting_idr");
        }
        if std::mem::take(&mut self.restart) {
            Admission::Restart
        } else {
            Admission::Decode
        }
    }

    pub fn decoded(&mut self, tag: u64) {
        self.needs_idr = false;
        self.has_ltr |= tag & MARK_LTR != 0;
    }

    /// The reference chain is broken until the next random access point.
    pub fn fail(&mut self) {
        self.needs_idr = true;
        self.has_ltr = false;
    }

    pub fn discard(&mut self) {
        self.fail();
        self.epoch = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDR: &[u8] = &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
    const DELTA: &[u8] = &[0, 0, 1, 0x41, 9];
    const H264: VideoCodec = VideoCodec::H264;
    const TAG: u64 = 1 << 16;

    #[test]
    fn splits_both_start_code_lengths_without_padding() {
        assert_eq!(nalus(IDR), [&[0x67u8, 1][..], &[0x68, 2], &[0x65, 3]]);
        assert!(nalus(&[0, 0, 1]).is_empty());
        assert!(nalus(b"").is_empty());
        assert!(is_random_access(VideoCodec::Hevc, &[0, 0, 1, 19 << 1, 1]));
        assert!(!is_random_access(VideoCodec::Hevc, &[0, 0, 1, 1 << 1, 1]));
    }

    #[test]
    fn waits_for_a_real_key_and_recovers_after_loss() {
        let waiting = Admission::Drop("waiting_idr");
        let mut g = Gate::new(H264);
        assert_eq!(g.admit(H264, TAG, false, DELTA), waiting);
        // A flag alone does not make a delta frame decodable.
        assert_eq!(g.admit(H264, TAG, true, DELTA), waiting);
        assert_eq!(g.admit(H264, TAG, true, IDR), Admission::Restart);
        g.decoded(TAG);
        assert_eq!(g.admit(H264, TAG, false, DELTA), Admission::Decode);
        g.fail();
        assert_eq!(g.admit(H264, TAG, false, DELTA), waiting);
        // A new producer epoch never reuses the old decoder, even when a delta
        // frame of that epoch arrives before its key.
        assert_eq!(g.admit(H264, 2 * TAG, false, DELTA), waiting);
        assert_eq!(g.admit(H264, 2 * TAG, true, IDR), Admission::Restart);
    }

    #[test]
    fn long_term_repair_needs_an_established_reference() {
        let mut g = Gate::new(H264);
        g.admit(H264, TAG, true, IDR);
        g.decoded(TAG);
        assert_eq!(
            g.admit(H264, TAG | USE_LTR, false, DELTA),
            Admission::Drop("missing_reference")
        );
        g.admit(H264, TAG, true, IDR);
        g.decoded(TAG | MARK_LTR);
        assert_eq!(
            g.admit(H264, TAG | USE_LTR, false, DELTA),
            Admission::Decode
        );
    }
}
