//! Synthetic picture and tone, encoded once with FFmpeg. Every picture carries
//! its number as a bar code, so a test can prove which one the browser shows.
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use deskpane_protocol::VideoCodec;

pub const FRAMES: usize = 240;
const KEY_EVERY: usize = 120;
/// Side of one of the 16 cells of the bar code, in pixels.
const CELL: usize = 48;
/// 5 ms of Opus at a constant 128 kbit/s.
const OPUS_BYTES: usize = 80;

pub struct Unit {
    pub key: bool,
    pub data: Vec<u8>,
}

/// One 4:2:0 picture: a gradient, a "window" that moves and a counter bar.
fn draw(index: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3 / 2];
    let (luma, chroma) = out.split_at_mut(w * h);
    let (left, top) = ((index * 8) % (w - w / 4), h / 3);
    for (y, row) in luma.chunks_exact_mut(w).enumerate() {
        for (x, px) in row.iter_mut().enumerate() {
            let window = (left..left + w / 4).contains(&x) && (top..top + h / 3).contains(&y);
            // Stripes stand for lines of text.
            *px = match window {
                true if y % 16 < 3 && (x - left) % 11 < 7 => 40,
                true => 225,
                false => 60 + (x * 60 / w + y * 40 / h) as u8,
            };
        }
    }
    for (bit, x) in (0..16).map(|bit| (bit, bit * CELL)) {
        for y in 0..CELL {
            luma[y * w + x..y * w + x + CELL].fill(if index >> bit & 1 == 1 { 235 } else { 16 });
        }
    }
    let (u, v) = chroma.split_at_mut(w * h / 4);
    u.fill(142);
    v.fill(116);
    out
}

/// Splits an Annex B stream at its access unit delimiters and drops those.
fn units(stream: &[u8], delimiter: &[u8]) -> Vec<Vec<u8>> {
    let mut starts: Vec<_> = stream
        .windows(delimiter.len())
        .enumerate()
        .filter_map(|(i, w)| (w == delimiter).then_some(i))
        .collect();
    starts.push(stream.len());
    starts
        .windows(2)
        .map(|s| {
            let unit = &stream[s[0] + delimiter.len()..s[1]];
            let next = unit.windows(3).position(|w| w == [0, 0, 1]).expect("a unit has a picture");
            [&[0], &unit[next..]].concat()
        })
        .collect()
}

fn ffmpeg(args: &[&str], out: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-v", "error", "-y"]).args(args).arg(out);
    command
}

pub fn video(dir: &Path, codec: VideoCodec, w: u32, h: u32) -> Vec<Unit> {
    let (name, delimiter, encoder): (_, &[u8], [&str; 6]) = match codec {
        VideoCodec::H264 => ("h264", &[0, 0, 0, 1, 9], [
            "-c:v", "libx264", "-x264-params",
            "keyint=120:min-keyint=120:scenecut=0:bframes=0:ref=1:sliced-threads=0:slices=1:aud=1:repeat-headers=1:colorprim=bt709:transfer=bt709:colormatrix=bt709",
            "-f", "h264",
        ]),
        _ => ("h265", &[0, 0, 0, 1, 0x46], [
            "-c:v", "libx265", "-x265-params",
            "keyint=120:min-keyint=120:scenecut=0:bframes=0:ref=1:aud=1:repeat-headers=1:log-level=error:colorprim=bt709:transfer=bt709:colormatrix=bt709",
            "-f", "hevc",
        ]),
    };
    let path = dir.join(format!("{w}x{h}.{name}"));
    if !path.exists() {
        let size = format!("{w}x{h}");
        let mut args = vec!["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-r", "60", "-i", "-"];
        args.extend(["-preset", "veryfast", "-tune", "zerolatency", "-b:v", "6M", "-maxrate", "6M", "-bufsize", "1M"]);
        args.extend(encoder);
        let part = path.with_extension("part");
        let mut child = ffmpeg(&args, &part).stdin(Stdio::piped()).spawn().expect("ffmpeg is installed");
        let mut input = child.stdin.take().unwrap();
        for i in 0..FRAMES {
            input.write_all(&draw(i, w as usize, h as usize)).unwrap();
        }
        drop(input);
        assert!(child.wait().unwrap().success());
        std::fs::rename(part, &path).unwrap();
    }
    let units = units(&std::fs::read(path).unwrap(), delimiter);
    assert_eq!(units.len(), FRAMES);
    units.into_iter().enumerate().map(|(i, data)| Unit { key: i % KEY_EVERY == 0, data }).collect()
}

/// Two seconds of a 440 Hz tone in packets of 5 ms.
pub fn tone(dir: &Path) -> Vec<Vec<u8>> {
    let path = dir.join("tone.opus-raw");
    if !path.exists() {
        let args = [
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2", "-map", "0", "-ac", "2",
            "-c:a", "libopus", "-application", "lowdelay", "-frame_duration", "5", "-vbr", "off",
            "-b:a", "128k", "-f", "data",
        ];
        assert!(ffmpeg(&args, &path).status().expect("ffmpeg is installed").success());
    }
    std::fs::read(path).unwrap().chunks_exact(OPUS_BYTES).map(<[u8]>::to_vec).collect()
}
