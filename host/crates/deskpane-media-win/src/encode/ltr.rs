//! Conservative recognition of the tested AMD HEVC Main 4K60 profile.
//! Different SPS/PPS layouts or multiple VCL slices fall back to IDR.
use super::{split_annex_b_nalus, CachedParameterSets};

pub(super) fn poc(ps: &CachedParameterSets, bytes: &[u8], reference: Option<u8>) -> Option<u8> {
    // Includes emulation-prevention bytes. Match through SPS LTR layout,
    // not VUI colorimetry. 4-bit POC, one short RPS, no SPS LTR entries.
    const SPS: &[u8] = &[
        0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0xb0, 0, 0, 3, 0, 0, 3, 0, 0x96, 0xa0, 1, 0xe0, 0x20, 2,
        0x1c, 0x5c, 0xf9, 0x24, 0x29, 0x59, 0x2f, 0x9f, 0xf8,
    ];
    if !ps.sps.as_ref()?.starts_with(SPS) || !ps.pps.as_ref()?.starts_with(&[0x44, 1, 0xe0]) {
        return None;
    }
    let units = split_annex_b_nalus(bytes);
    let mut slices = units
        .into_iter()
        .filter(|n| n.first().is_some_and(|b| b & 0x40 == 0));
    let n = slices.next()?;
    if slices.next().is_some() || n.len() < 6 || n[..2] != [2, 1] || n[2] >> 3 != 0b11010 {
        return None;
    }
    let poc = (n[2] & 7) << 1 | (n[3] >> 7);
    if let Some(mark) = reference {
        // explicit RPS, no inter prediction, zero negative/positive short
        // references, exactly one used long term picture at the expected POC.
        if n[3] & 0x7f != 0b0011010 || n[4] >> 4 != mark || n[4] & 0x0c != 0x0c {
            return None;
        }
        let delta = (n[4] & 3) << 1 | n[5] >> 7;
        if (poc > mark && delta & 4 == 0) || (poc < mark && delta != 2) || poc == mark {
            return None;
        }
    }
    Some(poc)
}
#[cfg(test)]
#[test]
fn only_a_single_verified_long_term_slice_can_bridge_loss() {
    let ps = CachedParameterSets {
        sps: Some(vec![
            0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0xb0, 0, 0, 3, 0, 0, 3, 0, 0x96, 0xa0, 1, 0xe0, 0x20,
            2, 0x1c, 0x5c, 0xf9, 0x24, 0x29, 0x59, 0x2f, 0x9f, 0xf8,
        ]),
        pps: Some(vec![0x44, 1, 0xe0]),
        vps: None,
    };
    let mut au = vec![0, 0, 1, 2, 1, 0xd3, 0x9a, 0x2f, 0x90];
    assert_eq!(poc(&ps, &au, Some(2)), Some(7));
    assert_eq!(poc(&ps, &au, Some(1)), None);
    assert_eq!(poc(&ps, &[au.clone(), au.clone()].concat(), Some(2)), None);
    au[6] |= 0x40;
    assert_eq!(poc(&ps, &au, Some(2)), None);
}
