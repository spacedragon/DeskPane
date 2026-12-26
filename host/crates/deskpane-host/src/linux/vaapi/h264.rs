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

pub(super) fn sequence(width: u32, height: u32, bt709: bool) -> Header {
    let mut h = Header::nal(0x67);
    h.write(100, 8);
    h.write(0, 8);
    h.write(52, 8);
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
    h.write(0, 6);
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
        let s = sequence(1280, 800, false);
        assert_eq!(
            &s.bytes[..13],
            &[0, 0, 0, 1, 0x67, 100, 0, 52, 0xac, 0x13, 0x12, 0x80, 0x50]
        );
        assert_ne!(
            sequence(1920, 1080, true).bytes,
            sequence(1920, 1088, true).bytes
        );
        assert_ne!(
            sequence(1918, 1080, true).bytes,
            sequence(1920, 1080, true).bytes
        );
        assert_eq!(slice(0).bytes[4], 0x65);
        assert_eq!(slice(1).bytes[4], 0x41);
        assert_ne!(slice(1).bytes, slice(2).bytes);
    }
}
