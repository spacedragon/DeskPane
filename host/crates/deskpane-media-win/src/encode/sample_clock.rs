//! HEVCVideoExtensionEncoder uses gaps in input PTS to enlarge subsequent
//! samples, even with a fixed sample duration. Skipping inputs to save bytes
//! must not buy a larger next frame. Only change the transform's own clock.
//! Keep the original QPC timestamps for delivery, including delayed outputs.
use super::EncodeError;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct SampleClock {
    pts: u64,
    pending: VecDeque<(u64, u64)>,
}

impl SampleClock {
    pub fn submit(&mut self, capture: u64, fps: u32) -> Result<u64, EncodeError> {
        if self.pending.len() >= 8 {
            return Err(EncodeError::Backend("software HEVC output backlog".into()));
        }
        let fps = u64::from(fps.max(1));
        self.pts += (1_000_000 + fps / 2) / fps;
        self.pending.push_back((self.pts, capture));
        Ok(self.pts)
    }

    pub fn restore(&mut self, pts: u64) -> Result<u64, EncodeError> {
        // The transform is synchronous with no B frames. Never substitute
        // the most recent capture if a sample is missing or reordered.
        match self.pending.pop_front() {
            Some((expected, capture)) if pts == expected => Ok(capture),
            _ => Err(EncodeError::Backend("unmatched software HEVC PTS".into())),
        }
    }
}

#[test]
fn gaps_do_not_inflate_codec_time_or_retime_delivery() {
    let mut c = SampleClock::default();
    assert_eq!(c.submit(50_001, 60).unwrap(), 16667);
    assert_eq!(c.submit(4_000_000, 60).unwrap(), 33334);
    assert_eq!(c.restore(16667).unwrap(), 50_001);
    assert_eq!(c.restore(33334).unwrap(), 4_000_000);
    assert!(c.restore(33334).is_err());
    for n in 0..8 {
        c.submit(n, 60).unwrap();
    }
    assert!(c.submit(9, 60).is_err());
    assert!(c.restore(0).is_err());
}
