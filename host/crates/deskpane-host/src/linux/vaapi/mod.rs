//! One short-lived driver process per video format. stdin is an inherited
//! SOCK_SEQPACKET socket; stdout carries length-prefixed Annex B access units.
//! The portal owns the pool and retains each sample until the reply.
mod driver;
mod h264;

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
    compact: bool,
}

impl Request {
    fn parse(words: [u32; 8]) -> Option<Self> {
        let [width, height, offset, pitch, fps, bps, matrix, key] = words;
        if ![width, height]
            .iter()
            .all(|n| (16..=4096).contains(n) && n % 2 == 0)
            || width.div_ceil(16) * height.div_ceil(16) > 36864
            || !(width * 4..=65536).contains(&pitch)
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

fn bounded_frame(
    sequence: &mut Sequence,
    mut r: Request,
    mut encode: impl FnMut(Request, u32, bool) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    for compact in [false, true] {
        let (index, changed) = sequence.advance(r);
        let data = encode(r, index, changed)?;
        let expected = if index == 0 { 5 } else { 1 };
        if !data
            .windows(4)
            .any(|n| n[..3] == [0, 0, 1] && n[3] & 31 == expected)
        {
            return None;
        }
        if index != 0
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

fn run(first: Request, dma: OwnedFd) -> Option<()> {
    let mut output = io::stdout().lock();
    let mut device = driver::Device::open(first.format)?;
    let mut sequence = Sequence::default();
    let mut current = Some((first, dma));
    while let Some((request, fd)) = current {
        if request.format != first.format {
            return None;
        }
        let data = bounded_frame(&mut sequence, request, |r, i, changed| {
            device.encode(fd.as_fd(), r, i, changed)
        })?;
        output.write_all(&(data.len() as u32).to_be_bytes()).ok()?;
        output.write_all(&data).ok()?;
        output.flush().ok()?;
        drop(fd);
        current = driver::receive();
    }
    Some(())
}

pub(crate) fn dispatch() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--portal-vaapi")) {
        let result = driver::bind_parent()
            .and_then(|_| driver::receive())
            .and_then(|(request, fd)| run(request, fd));
        std::process::exit(if result.is_some() { 0 } else { 1 });
    }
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
        assert!(Request::parse([3840, 2160, 0, 15360, 60, 16_000_000, 1, 0]).is_some());
        assert!(Request::parse([3840, 2160, 0, 15360, 120, 16_000_000, 1, 0]).is_none());
        input[2] = u32::MAX;
        assert!(Request::parse(input).is_none());
        input[2] = 0;
        input[3] = 1;
        assert!(Request::parse(input).is_none());
    }
}
