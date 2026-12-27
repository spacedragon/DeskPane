//! One short-lived driver process per video format. stdin is an inherited
//! SOCK_SEQPACKET socket; stdout carries length-prefixed Annex B access units.
//! The portal owns the pool and retains each sample until the reply.
mod driver;
mod h264;
mod openh264;

use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    width: u32,
    height: u32,
    bt709: bool,
}

#[derive(Clone, Copy)]
struct Request {
    format: Format,
    source: (u32, u32),
    offset: u32,
    pitch: u32,
    fps: u32,
    bps: u32,
    key: bool,
    compact: bool,
}

impl Request {
    fn level(self) -> u8 {
        // Annex A frame and macroblock-rate limits. Level 4.1 adds
        // bitrate but no more macroblocks than our 4.0 minimum.
        let blocks = self.format.width.div_ceil(16) * self.format.height.div_ceil(16);
        match (blocks, blocks * self.fps) {
            (..=8192, ..=245_760) => 40,
            (..=8704, ..=522_240) => 42,
            (..=22080, ..=589_824) => 50,
            (_, ..=983_040) => 51,
            _ => 52,
        }
    }

    fn surface(words: [u32; 10]) -> Option<Self> {
        let mut r = Self::parse(words[..8].try_into().ok()?)?;
        let (w, h) = (words[8], words[9]);
        if r.pitch == 0 {
            return (r.source == (w, h)).then_some(r);
        }
        if !(r.format.width..=4096).contains(&w)
            || !(r.format.height..=4096).contains(&h)
            || r.pitch < w * 4
        {
            return None;
        }
        r.offset.checked_add((h - 1) * r.pitch + w * 4)?;
        r.source = (w, h);
        Some(r)
    }

    fn parse(words: [u32; 8]) -> Option<Self> {
        let [width, height, offset, pitch, fps, bps, matrix, key] = words;
        if ![width, height]
            .iter()
            .all(|n| (16..=4096).contains(n) && n % 2 == 0)
            || width.div_ceil(16) * height.div_ceil(16) > 36864
            || !(pitch == 0 && offset == 0 || (width * 4..=65536).contains(&pitch))
            || !(1..=480).contains(&fps)
            // High 5.2 limits both frame size and macroblocks per second.
            || width.div_ceil(16) * height.div_ceil(16) * fps > 2_073_600
            || !(1..=240_000_000).contains(&bps)
            || matrix > 1
            || key > 1
        {
            return None;
        }
        offset.checked_add((height - 1) * pitch + width * 4)?;
        Some(Self {
            source: (width, height),
            format: Format {
                width,
                height,
                bt709: matrix != 0,
            },
            offset,
            pitch,
            fps,
            bps,
            key: key != 0,
            compact: false,
        })
    }
}

#[derive(Default)]
struct Sequence {
    next: u32,
    rate: Option<(u32, u32)>,
}

impl Sequence {
    fn advance(&mut self, request: Request) -> (u32, bool) {
        let upgrade = self
            .rate
            .is_some_and(|(fps, _)| request.level() > (Request { fps, ..request }).level());
        let index = if request.key || upgrade || self.next >= 1024 {
            0
        } else {
            self.next
        };
        self.next = index + 1;
        let rate = (request.fps, request.bps);
        let changed = self.rate.replace(rate).is_some_and(|old| old != rate);
        (index, changed)
    }
}

fn bounded_frame(
    sequence: &mut Sequence,
    mut r: Request,
    mut encode: impl FnMut(Request, u32, bool) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    for compact in [false, true] {
        let (index, changed) = sequence.advance(r);
        let data = encode(r, index, changed)?;
        let slice = data.windows(4).find_map(|n| {
            (n[..3] == [0, 0, 1] && matches!(n[3] & 31, 1 | 5)).then_some(n[3] & 31)
        })?;
        if index == 0 && slice != 5 {
            return None;
        }
        if slice != 5
            || (data.len() + deskpane_protocol::MEDIA_HEADER_LEN) as u64
                <= crate::video_stream::LEGACY_KEY_BYTES
        {
            return Some(data);
        }
        if compact {
            break;
        }
        // Retry this same retained picture once. Restore regular RC on the next P.
        r.key = true;
        r.compact = true;
        r.bps = (r.bps / 4).max(1);
    }
    None
}

fn run(first: Request, dma: OwnedFd, software: bool) -> Option<()> {
    enum Encoder {
        Va(Box<driver::Device>),
        Open(Box<openh264::Encoder>),
    }
    let mut output = io::stdout().lock();
    let mut device = if software {
        Encoder::Open(Box::new(openh264::Encoder::open(first)?))
    } else {
        Encoder::Va(Box::new(driver::Device::open(first.format)?))
    };
    let mut sequence = Sequence::default();
    let mut current = Some((first, dma));
    while let Some((request, fd)) = current {
        if request.format != first.format
            || request.source != first.source
            || (request.pitch == 0) != software
        {
            return None;
        }
        let file = std::fs::File::from(fd);
        let data = bounded_frame(&mut sequence, request, |r, i, changed| match &mut device {
            Encoder::Va(va) => va.encode(file.as_fd(), r, i, changed),
            Encoder::Open(open) => open.encode(&file, r, i, changed),
        })?;
        drop(file);
        output.write_all(&(data.len() as u32).to_be_bytes()).ok()?;
        output.write_all(&data).ok()?;
        output.flush().ok()?;
        current = driver::receive();
    }
    Some(())
}

pub(crate) fn dispatch() {
    let software = match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|v| v.to_str())
    {
        Some("--portal-vaapi") => false,
        Some("--portal-openh264") => true,
        _ => return,
    };
    let result = driver::bind_parent()
        .and_then(|_| driver::receive())
        .and_then(|(request, fd)| run(request, fd, software));
    std::process::exit(if result.is_some() { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn key_retry_includes_transport_header_and_stops_after_two_attempts() {
        let req = Request::parse([1920, 1080, 0, 7680, 60, 16_000_000, 1, 1]).unwrap();
        let limit =
            crate::video_stream::LEGACY_KEY_BYTES as usize - deskpane_protocol::MEDIA_HEADER_LEN;
        for sizes in [[limit, 0], [limit + 1, limit], [limit + 1, limit + 1]] {
            let mut calls = 0;
            let mut seq = Sequence::default();
            let result = bounded_frame(&mut seq, req, |r, i, changed| {
                assert_eq!((i, r.compact, changed), (0, calls == 1, calls == 1));
                let mut data = vec![0, 0, 1, 0x65];
                data.resize(sizes[calls], 0);
                calls += 1;
                Some(data)
            });
            assert_eq!(calls, if sizes[0] == limit { 1 } else { 2 });
            assert_eq!(result.is_some(), sizes[1] <= limit);
            assert_eq!(seq.advance(Request { key: false, ..req }), (1, calls == 2));
        }
    }

    #[test]
    fn levels_cover_real_macroblock_rates() {
        for (w, h, fps, level) in [
            (1280, 800, 60, 40),
            (1920, 1080, 60, 42),
            (1920, 1080, 120, 51),
            (2560, 1440, 60, 51),
            (2560, 1440, 120, 52),
            (3840, 2160, 60, 52),
        ] {
            let r = Request::parse([w, h, 0, w * 4, fps, 16_000_000, 1, 0]).unwrap();
            let sps = h264::sequence(w, h, true, r.level());
            assert_eq!(sps.bytes[7], level);
        }
    }

    #[test]
    fn limits_and_key_requests() {
        let mut input = [1920, 1080, 0, 7680, 60, 16_000_000, 1, 0];
        let mut req = Request::parse(input).unwrap();
        let mut seq = Sequence::default();
        assert_eq!(seq.advance(req), (0, false));
        req.bps = 4_000_000;
        assert_eq!(seq.advance(req), (1, true));
        req.fps = 120;
        req.bps = 16_000_000;
        assert_eq!(seq.advance(req), (0, true));
        req.key = true;
        assert_eq!(seq.advance(req), (0, false));
        assert!(Request::parse([3840, 2160, 0, 15360, 60, 16_000_000, 1, 0]).is_some());
        assert!(Request::parse([3840, 2160, 0, 15360, 120, 16_000_000, 1, 0]).is_none());
        input[2] = u32::MAX;
        assert!(Request::parse(input).is_none());
        input[2] = 0;
        input[3] = 1;
        assert!(Request::parse(input).is_none());
    }
}
