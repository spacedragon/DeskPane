//! Checks in the bitstream that a HEVC picture stores or uses the one
//! long-term reference as requested. Unlike `ltr`, which recognizes the exact
//! bytes of one AMD Media Foundation profile, this reads the syntax and works
//! for every level, picture size and POC length. Anything unusual is rejected,
//! which costs an IDR instead of a broken picture.
use super::{split_annex_b_nalus, CachedParameterSets};

struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    /// Starts after the NAL unit header and drops emulation prevention bytes.
    fn new(nal: &[u8], limit: usize) -> Self {
        let mut data = Vec::with_capacity(limit.min(nal.len()));
        let mut zeros = 0;
        for &byte in nal.iter().skip(2).take(limit) {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data.push(byte);
        }
        Self { data, at: 0 }
    }

    fn flag(&mut self) -> Option<bool> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(bit == 1)
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0, |value, _| Some(value << 1 | u32::from(self.flag()?)))
    }

    /// `ue(v)`
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
}

/// Number of pictures in an explicitly coded short-term reference set.
fn short_term_set(b: &mut Bits, index: u32) -> Option<u32> {
    if index > 0 && b.flag()? {
        return None; // predicted from another set
    }
    let count = b.ue()?.checked_add(b.ue()?).filter(|n| *n <= 16)?;
    for _ in 0..count {
        b.ue()?;
        b.flag()?;
    }
    Some(count)
}

struct Sequence {
    poc_bits: u32,
    short_term_sets: Vec<u32>,
}

fn sequence(nal: &[u8]) -> Option<Sequence> {
    let mut b = Bits::new(nal, 256);
    b.bits(4)?;
    if b.bits(3)? != 0 {
        return None; // temporal sub-layers
    }
    // Nesting flag, then profile, tier and level.
    b.bits(1)?;
    b.bits(32)?;
    b.bits(32)?;
    b.bits(32)?;
    b.ue()?;
    if b.ue()? != 1 {
        return None; // not 4:2:0
    }
    b.ue()?;
    b.ue()?;
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    b.ue()?;
    b.ue()?;
    let poc_bits = b.ue()?.checked_add(4).filter(|n| *n <= 16)?;
    b.flag()?;
    // Three buffer sizes and six block sizes.
    for _ in 0..9 {
        b.ue()?;
    }
    if b.flag()? {
        return None; // scaling lists
    }
    b.bits(2)?;
    if b.flag()? {
        b.bits(8)?;
        b.ue()?;
        b.ue()?;
        b.bits(1)?;
    }
    let count = b.ue()?.min(65);
    let mut short_term_sets = Vec::new();
    for index in 0..count {
        short_term_sets.push(short_term_set(&mut b, index)?);
    }
    // Long-term references present, but none of them fixed in the SPS.
    (count <= 64 && b.flag()? && b.ue()? == 0).then_some(Sequence {
        poc_bits,
        short_term_sets,
    })
}

/// Returns the POC bits of the only slice in `au`, a P slice of a reference
/// picture. With `mark`, the picture must predict from nothing but the
/// long-term picture that has those POC bits.
pub(super) fn poc(ps: &CachedParameterSets, au: &[u8], mark: Option<u32>) -> Option<u32> {
    const TRAIL_R: u8 = 1;
    const P: u32 = 1;
    let sps = sequence(ps.sps.as_ref()?)?;
    let mut pps = Bits::new(ps.pps.as_ref()?, 16);
    pps.ue()?;
    pps.ue()?;
    pps.flag()?;
    let output_flag = pps.flag()?;
    let extra_bits = pps.bits(3)?;

    let units = split_annex_b_nalus(au);
    let mut slices = units
        .into_iter()
        .filter(|n| n.first().is_some_and(|b| b & 0x40 == 0));
    let slice = slices.next()?;
    if slices.next().is_some() || slice[0] >> 1 != TRAIL_R {
        return None;
    }
    let mut b = Bits::new(slice, 64);
    if !b.flag()? {
        return None;
    }
    b.ue()?;
    b.bits(extra_bits)?;
    if b.ue()? != P {
        return None;
    }
    if output_flag {
        b.flag()?;
    }
    let poc = b.bits(sps.poc_bits)?;
    let Some(mark) = mark else { return Some(poc) };

    let sets = sps.short_term_sets.len() as u32;
    let short_term = if b.flag()? {
        let index = b.bits(sets.max(1).next_power_of_two().trailing_zeros())?;
        *sps.short_term_sets.get(index as usize)?
    } else {
        short_term_set(&mut b, sets)?
    };
    // One long-term picture, and it is used.
    if short_term != 0 || b.ue()? != 1 || b.bits(sps.poc_bits)? != mark || !b.flag()? {
        return None;
    }
    // The mark is always younger than one POC period.
    let wraps = u32::from(poc < mark);
    let right_period = !b.flag()? || b.ue()? == wraps;
    (poc != mark && right_period).then_some(poc)
}

#[cfg(test)]
mod tests {
    use super::*;

    // From AMDh265Encoder at 4K60, the profile that `ltr` is pinned to.
    fn amd_sets() -> CachedParameterSets {
        CachedParameterSets {
            sps: Some(vec![
                0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0xb0, 0, 0, 3, 0, 0, 3, 0, 0x96, 0xa0, 1, 0xe0,
                0x20, 2, 0x1c, 0x5c, 0xf9, 0x24, 0x29, 0x59, 0x2f, 0x9f, 0xf8,
            ]),
            pps: Some(vec![0x44, 1, 0xe0]),
            vps: None,
        }
    }

    #[derive(Default)]
    struct Writer(Vec<bool>);

    impl Writer {
        fn bits(&mut self, value: u32, count: u32) -> &mut Self {
            self.0.extend((0..count).rev().map(|i| value >> i & 1 == 1));
            self
        }

        fn ue(&mut self, value: u32) -> &mut Self {
            let len = 32 - (value + 1).leading_zeros();
            self.bits(0, len - 1).bits(value + 1, len)
        }

        fn nal(&self, header: [u8; 2]) -> Vec<u8> {
            let mut out = header.to_vec();
            let mut zeros = 0;
            for byte in self.0.chunks(8) {
                let byte = byte.iter().fold(0, |v, b| v << 1 | u8::from(*b)) << (8 - byte.len());
                if zeros >= 2 && byte <= 3 {
                    out.push(3);
                    zeros = 0;
                }
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                out.push(byte);
            }
            out
        }
    }

    /// High tier level 5.1 with 8 POC bits and one short-term set.
    fn wide_sets() -> CachedParameterSets {
        let mut sps = Writer::default();
        sps.bits(0, 7).bits(1, 1);
        sps.bits(0x2160_0000, 32).bits(0, 32).bits(153, 32);
        sps.ue(0)
            .ue(1)
            .ue(3840)
            .ue(2160)
            .bits(0, 1)
            .ue(0)
            .ue(0)
            .ue(4);
        sps.bits(1, 1).ue(2).ue(0).ue(0);
        sps.ue(0).ue(3).ue(0).ue(3).ue(1).ue(1);
        sps.bits(0, 1).bits(0, 2).bits(0, 1);
        sps.ue(1).ue(1).ue(0).ue(0).bits(1, 1);
        sps.bits(1, 1).ue(0).bits(0, 8);
        let mut pps = Writer::default();
        pps.ue(0).ue(0).bits(0, 2).bits(0, 3).bits(0, 8);
        CachedParameterSets {
            sps: Some(sps.nal([0x42, 1])),
            pps: Some(pps.nal([0x44, 1])),
            vps: None,
        }
    }

    struct Slice {
        poc: u32,
        short_term: u32,
        marks: Vec<(u32, bool, Option<u32>)>,
    }

    fn slice(s: &Slice) -> Vec<u8> {
        let mut w = Writer::default();
        w.bits(1, 1).ue(0).ue(1).bits(s.poc, 8).bits(0, 1);
        w.bits(0, 1).ue(s.short_term).ue(0);
        for _ in 0..s.short_term {
            w.ue(0).bits(1, 1);
        }
        w.ue(s.marks.len() as u32);
        for (poc, used, wraps) in &s.marks {
            w.bits(*poc, 8)
                .bits(u32::from(*used), 1)
                .bits(u32::from(wraps.is_some()), 1);
            if let Some(wraps) = wraps {
                w.ue(*wraps);
            }
        }
        w.bits(0xffff, 16);
        [vec![0, 0, 0, 1], w.nal([2, 1])].concat()
    }

    #[test]
    fn agrees_with_the_pinned_media_foundation_profile() {
        let ps = amd_sets();
        let mut au = vec![0, 0, 1, 2, 1, 0xd3, 0x9a, 0x2f, 0x90];
        assert_eq!(super::super::ltr::poc(&ps, &au, Some(2)), Some(7));
        assert_eq!(poc(&ps, &au, Some(2)), Some(7));
        assert_eq!(poc(&ps, &au, None), Some(7));
        assert_eq!(poc(&ps, &au, Some(1)), None);
        assert_eq!(poc(&ps, &[au.clone(), au.clone()].concat(), Some(2)), None);
        au[6] |= 0x40;
        assert_eq!(poc(&ps, &au, Some(2)), None);
    }

    #[test]
    fn accepts_other_levels_and_poc_lengths() {
        let ps = wide_sets();
        let check = |s: Slice, mark| poc(&ps, &slice(&s), mark);
        let ltr = |poc, mark| Slice {
            poc,
            short_term: 0,
            marks: vec![mark],
        };
        assert_eq!(check(ltr(200, (190, true, None)), Some(190)), Some(200));
        assert_eq!(check(ltr(200, (190, true, Some(0))), Some(190)), Some(200));
        assert_eq!(check(ltr(3, (250, true, Some(1))), Some(250)), Some(3));
        // Wrong picture, unused reference, wrong period, itself.
        assert_eq!(check(ltr(200, (191, true, None)), Some(190)), None);
        assert_eq!(check(ltr(200, (190, false, None)), Some(190)), None);
        assert_eq!(check(ltr(3, (250, true, Some(0))), Some(250)), None);
        assert_eq!(check(ltr(190, (190, true, None)), Some(190)), None);
        // Another reference besides the confirmed one.
        let marks = vec![(190, true, None)];
        assert_eq!(
            check(
                Slice {
                    poc: 200,
                    short_term: 1,
                    marks
                },
                Some(190)
            ),
            None
        );
        let marks = vec![(190, true, None), (180, true, None)];
        assert_eq!(
            check(
                Slice {
                    poc: 200,
                    short_term: 0,
                    marks
                },
                Some(190)
            ),
            None
        );
        // An ordinary picture only reports its POC.
        let plain = Slice {
            poc: 42,
            short_term: 1,
            marks: vec![],
        };
        assert_eq!(check(plain, None), Some(42));
    }

    #[test]
    fn truncated_or_missing_syntax_is_rejected() {
        let ps = wide_sets();
        let au = slice(&Slice {
            poc: 200,
            short_term: 0,
            marks: vec![(190, true, None)],
        });
        for len in 0..9 {
            assert_eq!(poc(&ps, &au[..len], Some(190)), None, "{len}");
        }
        assert_eq!(poc(&CachedParameterSets::default(), &au, None), None);
        let sps = ps.sps.as_ref().unwrap();
        for len in 0..sps.len() - 1 {
            let cut = CachedParameterSets {
                sps: Some(sps[..len].to_vec()),
                ..ps.clone()
            };
            let _ = poc(&cut, &au, Some(190));
        }
    }
}
