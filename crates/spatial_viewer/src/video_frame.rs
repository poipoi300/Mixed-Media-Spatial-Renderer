//! Frames can change size after a seek or within a stream. Read the dimensions
//! after FFmpeg has applied display matrices and filters. Passthrough is essential:
//! the muxer must never duplicate or drop a frame after its header is emitted.
use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Read},
    time::Duration,
};

use bevy::prelude::*;
use crossbeam_channel::{bounded, Sender};

use crate::{
    ffmpeg_pipe::{spawn_ffmpeg_stream_with_stderr, FfmpegStream},
    media_decode::DecodedImage,
};

pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;
pub const FRAME_FILTER: &str = "format=rgba,showinfo=checksum=0";
pub const OUTPUT: [&str; 9] = [
    "-nostats",
    "-loglevel",
    "info",
    "-noautoscale",
    "-threads:v",
    "1",
    "-f",
    "rawvideo",
    "pipe:1",
];

pub fn rgba_bytes(size: UVec2) -> Option<usize> {
    let pixels = u64::from(size.x) * u64::from(size.y);
    (size.min_element() > 0 && pixels <= (MAX_FRAME_BYTES / 4) as u64).then(|| pixels as usize * 4)
}

#[derive(Debug)]
struct Header {
    size: UVec2,
    pts: i64,
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_once(key)?.1.split_whitespace().next()
}

fn header(line: &str) -> Option<Header> {
    let (w, h) = field(line, " s:")?.split_once('x')?;
    let size = UVec2::new(w.parse().ok()?, h.parse().ok()?);
    let pts = field(line, " pts:")?.parse().ok()?;
    (field(line, " fmt:")? == "rgba").then_some(Header { size, pts })
}

fn headers(stderr: impl Read, tx: Sender<Header>) -> String {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut diagnostic = String::new();
    loop {
        line.clear();
        match reader.by_ref().take(4096).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            _ => {}
        }
        let line = String::from_utf8_lossy(&line);
        if line.starts_with("[Parsed_showinfo_") {
            if let Some(meta) = header(&line) {
                if tx.send(meta).is_err() {
                    break;
                }
            }
        } else if diagnostic.len() < 16384 {
            diagnostic.push_str(&line);
        }
    }
    diagnostic
}

pub fn spawn<T: Send + 'static>(
    name: String,
    args: Vec<OsString>,
    side: u32,
    ahead: usize,
    map: impl Fn(DecodedImage, i64) -> T + Send + 'static,
) -> anyhow::Result<FfmpegStream<T>> {
    let (tx, rx) = bounded::<Header>(256);
    spawn_ffmpeg_stream_with_stderr(
        name,
        args,
        ahead,
        move |stdout| {
            let mut first = [0];
            stdout.read_exact(&mut first)?;
            let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid FFmpeg frame");
            let meta = rx
                .recv_timeout(Duration::from_secs(30))
                .map_err(|_| invalid())?;
            let mut bytes = vec![0; rgba_bytes(meta.size).ok_or_else(invalid)?];
            bytes[0] = first[0];
            stdout.read_exact(&mut bytes[1..]).map_err(|_| invalid())?;
            Ok(map(DecodedImage::video(meta.size, bytes, side), meta.pts))
        },
        move |stderr| headers(stderr, tx),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_presentation_timestamps_and_dimensions_after_rotation() {
        let (tx, rx) = bounded(3);
        headers(&b"[Parsed_showinfo_1 @ 0x12] n: 0 pts: -10000 fmt:rgba sar:1/1 s:320x180 i:P\n[Parsed_showinfo_1 @ 0x12] n: 1 pts: 3000000 fmt:rgba sar:1/1 s:181x321 i:P\n"[..],tx);
        assert_eq!(
            rx.iter().map(|h| (h.pts, h.size)).collect::<Vec<_>>(),
            [
                (-10000, UVec2::new(320, 180)),
                (3000000, UVec2::new(181, 321))
            ]
        );
        for size in [UVec2::ZERO, UVec2::splat(u32::MAX), UVec2::splat(16384)] {
            assert!(rgba_bytes(size).is_none());
        }
    }
}
