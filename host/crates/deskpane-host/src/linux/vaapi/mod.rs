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
    offset: u32,
    pitch: u32,
    fps: u32,
    bps: u32,
    key: bool,
}

impl Request {
    fn parse(words: [u32; 8]) -> Option<Self> {
        let [width, height, offset, pitch, fps, bps, matrix, key] = words;
        if ![width, height]
            .iter()
            .all(|n| (16..=4096).contains(n) && n % 2 == 0)
            || width.div_ceil(16) * height.div_ceil(16) > 36864
            || !(pitch == 0 && offset == 0 || (width * 4..=65536).contains(&pitch))
            || !(1..=480).contains(&fps)
            || !(1..=240_000_000).contains(&bps)
            || matrix > 1
            || key > 1
        {
            return None;
        }
        offset.checked_add((height - 1) * pitch + width * 4)?;
        Some(Self {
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
        let index = if request.key || self.next >= 1024 {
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

fn run(first: Request, dma: OwnedFd, software: bool) -> Option<()> {
    enum Encoder {
        Va(driver::Device),
        Open(openh264::Encoder),
    }
    let mut output = io::stdout().lock();
    let mut device = if software {
        Encoder::Open(openh264::Encoder::open(first)?)
    } else {
        Encoder::Va(driver::Device::open(first.format)?)
    };
    let mut sequence = Sequence::default();
    let mut current = Some((first, dma));
    while let Some((request, fd)) = current {
        if request.format != first.format || (request.pitch == 0) != software {
            return None;
        }
        let (index, changed) = sequence.advance(request);
        let data = match &mut device {
            Encoder::Va(va) => va.encode(fd.as_fd(), request, index, changed)?,
            Encoder::Open(open) => open.encode(fd, request, index, changed)?,
        };
        let expected = if index == 0 { 5 } else { 1 };
        if !data
            .windows(4)
            .any(|n| n[..3] == [0, 0, 1] && n[3] & 31 == expected)
        {
            return None;
        }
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
    let result = driver::receive().and_then(|(request, fd)| run(request, fd, software));
    std::process::exit(if result.is_some() { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(seq.advance(req), (2, true));
        req.key = true;
        assert_eq!(seq.advance(req), (0, false));
        input[2] = u32::MAX;
        assert!(Request::parse(input).is_none());
        input[2] = 0;
        input[3] = 1;
        assert!(Request::parse(input).is_none());
    }
}
