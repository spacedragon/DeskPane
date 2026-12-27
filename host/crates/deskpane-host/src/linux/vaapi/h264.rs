//! Packed headers for a progressive High profile IP stream with one short-term
//! reference. The driver writes the slice payload and emulation prevention bytes.
#[derive(Default)]
pub(super) struct Header {
    pub bytes: Vec<u8>,
    pub bits: u32,
}

impl Header {
    fn nal(kind: u8) -> Self {
        Self {
            bytes: vec![0, 0, 0, 1, kind],
            bits: 40,
        }
    }

    fn write(&mut self, value: u32, len: u32) {
        for shift in (0..len).rev() {
            if self.bits.is_multiple_of(8) {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |=
                (((value >> shift) & 1) << (7 - self.bits % 8)) as u8;
            self.bits += 1;
        }
    }

    fn flag(&mut self, value: bool) {
        self.write(u32::from(value), 1);
    }

    fn ue(&mut self, value: u32) {
        let code = value + 1;
        self.write(code, 2 * (32 - code.leading_zeros()) - 1);
    }

    fn finish(mut self) -> Self {
        self.flag(true);
        self.bits = self.bits.next_multiple_of(8);
        self
    }
}

pub(super) fn sequence(width: u32, height: u32, bt709: bool, level: u8) -> Header {
    let mut h = Header::nal(0x67);
    h.write(100, 8);
    h.write(0, 8);
    h.write(u32::from(level), 8);
    h.ue(0);
    h.ue(1); // 4:2:0
    h.ue(0);
    h.ue(0);
    h.write(0, 2);
    h.ue(8); // 12-bit frame_num and pic_order_cnt_lsb
    h.ue(0);
    h.ue(8);
    h.ue(1);
    h.flag(false);
    h.ue(width.div_ceil(16) - 1);
    h.ue(height.div_ceil(16) - 1);
    h.flag(true);
    h.flag(true);
    let right = (width.next_multiple_of(16) - width) / 2;
    let bottom = (height.next_multiple_of(16) - height) / 2;
    h.flag(right + bottom != 0);
    if right + bottom != 0 {
        h.ue(0);
        h.ue(right);
        h.ue(0);
        h.ue(bottom);
    }
    // VUI video signal type: full-range RGB source converted by VPP.
    h.flag(true);
    h.write(0, 2);
    h.flag(true);
    h.write(5, 3);
    h.flag(true);
    h.flag(true);
    for _ in 0..3 {
        h.write(if bt709 { 1 } else { 6 }, 8);
    }
    h.write(0, 5);
    h.flag(true); // bitstream_restriction_flag
    h.flag(true); // motion_vectors_over_pic_boundaries_flag
    h.ue(0);
    h.ue(0);
    h.ue(16);
    h.ue(16);
    h.ue(0); // max_num_reorder_frames
    h.ue(1); // max_dec_frame_buffering: one short-term reference
    h.finish()
}

pub(super) fn picture() -> Header {
    let mut h = Header::nal(0x68);
    h.ue(0);
    h.ue(0);
    h.flag(true); // CABAC
    h.flag(false);
    h.ue(0);
    h.ue(0);
    h.ue(0);
    h.write(0, 3);
    h.ue(0);
    h.ue(0);
    h.ue(0);
    h.flag(true); // deblocking filter control
    h.write(0, 2);
    h.finish()
}

pub(super) fn slice(index: u32) -> Header {
    let key = index == 0;
    let mut h = Header::nal(if key { 0x65 } else { 0x41 });
    h.ue(0);
    h.ue(if key { 2 } else { 0 });
    h.ue(0);
    h.write(index, 12);
    if key {
        h.ue(0);
    }
    h.write(index * 2, 12);
    if !key {
        h.write(0, 2);
    }
    h.write(0, if key { 2 } else { 1 });
    if !key {
        h.ue(0);
    }
    h.ue(0); // slice_qp_delta
    h.ue(0);
    h.ue(0);
    h.ue(0);
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_headers_match_reference_and_signal_cropping() {
        assert_eq!(picture().bytes, [0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
        let s = sequence(1280, 800, false, 40);
        assert_eq!(
            &s.bytes[..13],
            &[0, 0, 0, 1, 0x67, 100, 0, 40, 0xac, 0x13, 0x12, 0x80, 0x50]
        );
        assert_ne!(
            sequence(1920, 1080, true, 42).bytes,
            sequence(1920, 1088, true, 42).bytes
        );
        assert_ne!(
            sequence(1918, 1080, true, 42).bytes,
            sequence(1920, 1080, true, 42).bytes
        );
        assert_eq!(slice(0).bytes[4], 0x65);
        assert_eq!(slice(1).bytes[4], 0x41);
        assert_ne!(slice(1).bytes, slice(2).bytes);
    }
}

#[cfg(test)]
mod vui_tests {
    struct Reader<'a>(&'a [u8], usize);

    impl Reader<'_> {
        fn bits(&mut self, n: usize) -> u32 {
            (0..n).fold(0, |v, _| {
                let i = self.1;
                self.1 += 1;
                v * 2 + u32::from((self.0[i / 8] >> (7 - i % 8)) & 1)
            })
        }

        fn ue(&mut self) -> u32 {
            let mut n = 0;
            while self.bits(1) == 0 {
                n += 1;
            }
            (1 << n) - 1 + self.bits(n)
        }
    }

    #[test]
    fn progressive_full_range_no_reordering() {
        for (bt709, color) in [(true, 1), (false, 6)] {
            let s = super::sequence(1920, 1080, bt709, 42);
            let mut r = Reader(&s.bytes, 40);
            assert_eq!(r.bits(24), 100 << 16 | 42);
            assert_eq!(std::array::from_fn(|_| r.ue()), [0, 1, 0, 0]);
            assert_eq!(r.bits(2), 0);
            assert_eq!(std::array::from_fn(|_| r.ue()), [8, 0, 8, 1]);
            assert_eq!(r.bits(1), 0);
            assert_eq!((r.ue(), r.ue()), (119, 67));
            assert_eq!(r.bits(3), 7);
            assert_eq!(std::array::from_fn(|_| r.ue()), [0, 0, 0, 4]);
            assert_eq!(r.bits(9), 0b100110111);
            assert_eq!(std::array::from_fn(|_| r.bits(8)), [color; 3]);
            assert_eq!(r.bits(7), 3);
            assert_eq!(std::array::from_fn(|_| r.ue()), [0, 0, 16, 16, 0, 1]);
            assert_eq!(r.bits(1), 1);
        }
    }
}
