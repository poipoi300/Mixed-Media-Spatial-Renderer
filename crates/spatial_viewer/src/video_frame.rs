//! Frames can change size after a seek or within a stream. Read the dimensions
//! after FFmpeg has applied display matrices and filters. Passthrough is essential:
//! the muxer must never duplicate or drop a frame after its header is emitted.
use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Read},
    process::Command,
    time::{Duration, Instant},
};

use bevy::prelude::*;
use crossbeam_channel::{bounded, Sender};

use crate::{
    ffmpeg_pipe::{spawn_ffmpeg_stream_with_stderr, FfmpegStream},
    media_decode::video_extent,
};

pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;
pub const FRAME_FILTER: &str = "format=rgba,showinfo=checksum=0";
pub const NATIVE_FILTER: &str = concat!(
    "format=pix_fmts=nv12|p010le|yuv420p|yuv422p|yuv444p|",
    "yuv420p10le|yuv422p10le|yuv444p10le|yuvj420p|yuvj422p|yuvj444p|rgba,",
    "showinfo=checksum=0"
);
/// Match the shader's chroma interpolation wherever CPU consumers need RGBA.
pub const CHROMA_FILTER: &str = "bilinear+full_chroma_int+accurate_rnd";
pub const OUTPUT: [&str; 13] = [
    "-sws_flags",
    CHROMA_FILTER,
    "-nostats",
    "-loglevel",
    "info",
    "-noautoscale",
    "-flush_packets",
    "1",
    "-threads:v",
    "1",
    "-f",
    "rawvideo",
    "pipe:1",
];

/// Probe once while probing a video, off the viewer thread. Old FFmpeg
/// lacks fps_mode and recent releases have removed vsync.
pub(crate) fn passthrough_args() -> [&'static str; 2] {
    static ARGS: std::sync::OnceLock<[&str; 2]> = std::sync::OnceLock::new();
    *ARGS.get_or_init(|| {
        let mut command = Command::new("ffmpeg");
        command.args(["-fps_mode", "passthrough", "-version"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        if crate::ffmpeg_pipe::run_command_bounded(command, 0, deadline)
            .is_ok_and(|output| output.status.success())
        {
            ["-fps_mode", "passthrough"]
        } else {
            ["-vsync", "0"]
        }
    })
}

pub fn rgba_bytes(size: UVec2) -> Option<usize> {
    let pixels = u64::from(size.x) * u64::from(size.y);
    (size.min_element() > 0 && pixels <= (MAX_FRAME_BYTES / 4) as u64).then(|| pixels as usize * 4)
}

/// The coefficients and layout travel with each frame, including after
/// a filter graph reinitialization. Bytes per sample is zero for RGBA.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Planes {
    pub subsample: [u32; 2],
    pub bytes: u32,
    pub interleaved: u32,
    pub origin: [f32; 2],
    pub shift: u32,
    pub full: u32,
    pub kr: f32,
    pub kb: f32,
}

impl Planes {
    pub fn parse(fmt: &str, location: &str) -> Option<Self> {
        let subsample = match fmt {
            "rgba" => return Some(Self::default()),
            "nv12" | "p010le" | "yuv420p" | "yuvj420p" | "yuv420p10le" => [2, 2],
            "yuv422p" | "yuvj422p" | "yuv422p10le" => [2, 1],
            "yuv444p" | "yuvj444p" | "yuv444p10le" => [1, 1],
            _ => return None,
        };
        let left = matches!(
            location,
            "left" | "topleft" | "bottomleft" | "top-left" | "bottom-left"
        );
        let y = match location {
            "top" | "topleft" | "top-left" => 0.0,
            "bottom" | "bottomleft" | "bottom-left" => 1.0,
            _ => 0.5,
        };
        Some(Self {
            subsample,
            bytes: if fmt.ends_with("10le") { 2 } else { 1 },
            interleaved: u32::from(matches!(fmt, "nv12" | "p010le")),
            origin: [
                if left || subsample[0] == 1 { 0.0 } else { 0.5 },
                if subsample[1] == 1 { 0.0 } else { y },
            ],
            shift: if fmt == "p010le" { 6 } else { 0 },
            full: u32::from(fmt.starts_with("yuvj")),
            kr: 0.299,
            kb: 0.114,
        })
    }

    pub fn color(&mut self, range: &str, space: &str) {
        match range {
            "pc" | "jpeg" | "full" => self.full = 1,
            "tv" | "mpeg" | "limited" => self.full = 0,
            _ => {}
        }
        (self.kr, self.kb) = match space {
            "bt709" => (0.2126, 0.0722),
            "bt2020nc" | "bt2020_ncl" => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
    }

    pub fn len(self, size: UVec2) -> Option<usize> {
        if self.bytes == 0 {
            return rgba_bytes(size);
        }
        let w = u64::from(size.x);
        let h = u64::from(size.y);
        if size.min_element() == 0 || w * h > MAX_FRAME_BYTES as u64 {
            return None;
        }
        let c = w.div_ceil(self.subsample[0].into()) * h.div_ceil(self.subsample[1].into());
        let len = (w * h + 2 * c) * u64::from(self.bytes);
        (len <= MAX_FRAME_BYTES as u64).then_some(len as usize)
    }
}

#[derive(Debug)]
pub struct Frame {
    pub source: UVec2,
    pub size: UVec2,
    pub planes: Planes,
    pub bytes: Vec<u8>,
}

impl Frame {
    /// One array layer index followed by word-aligned packed pixels.
    pub fn upload_bytes(&self) -> usize {
        4 + self.bytes.len().next_multiple_of(4)
    }

    #[cfg(test)]
    pub fn rgba(size: UVec2, bytes: Vec<u8>) -> Self {
        Self {
            source: size,
            size,
            planes: Planes::default(),
            bytes,
        }
    }
}

#[derive(Debug)]
struct Header {
    size: UVec2,
    pts: i64,
    planes: Planes,
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_once(key)?.1.split_whitespace().next()
}

fn header(line: &str) -> Option<Header> {
    let (w, h) = field(line, " s:")?.split_once('x')?;
    let size = UVec2::new(w.parse().ok()?, h.parse().ok()?);
    let pts = field(line, " pts:")?.parse().ok()?;
    let planes = Planes::parse(
        field(line, " fmt:")?,
        field(line, " cl:").unwrap_or("center"),
    )?;
    Some(Header { size, pts, planes })
}

fn headers(stderr: impl Read, tx: Sender<Header>) -> String {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut diagnostic = String::new();
    let mut pending = None;
    loop {
        line.clear();
        match reader.by_ref().take(4096).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            _ => {}
        }
        let line = String::from_utf8_lossy(&line);
        if line.starts_with("[Parsed_showinfo_") {
            if let Some(meta) = header(&line) {
                if meta.planes.bytes == 0 {
                    if tx.send(meta).is_err() {
                        break;
                    }
                } else {
                    pending = Some(meta);
                }
            }
            if let Some(range) = field(&line, " color_range:") {
                if let Some(mut meta) = pending.take() {
                    meta.planes
                        .color(range, field(&line, " color_space:").unwrap_or(""));
                    if tx.send(meta).is_err() {
                        break;
                    }
                }
            }
        } else if diagnostic.len() < 16384
            && (line.contains("Error")
                || line.contains("error")
                || line.contains("no streams")
                || line.contains("does not contain any stream"))
        {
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
    map: impl Fn(Frame, i64) -> T + Send + 'static,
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
            let len = meta
                .planes
                .len(meta.size)
                .filter(|&len| len <= MAX_FRAME_BYTES - 4)
                .ok_or_else(invalid)?;
            let mut bytes = vec![0; len];
            bytes[0] = first[0];
            stdout.read_exact(&mut bytes[1..]).map_err(|_| invalid())?;
            let size = video_extent(meta.size, side);
            if meta.size.y > 65535 * 8
                || u64::from(size.x) * u64::from(meta.size.y) * 16 > MAX_FRAME_BYTES as u64
            {
                return Err(invalid());
            }
            Ok(map(
                Frame {
                    source: meta.size,
                    size,
                    planes: meta.planes,
                    bytes,
                },
                meta.pts,
            ))
        },
        move |stderr| headers(stderr, tx),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_planes_keep_odd_chroma_rows_and_word_alignment() {
        for (format, bytes) in [
            ("nv12", 27),
            ("p010le", 54),
            ("yuv420p", 27),
            ("yuv420p10le", 54),
            ("yuv422p", 33),
            ("yuv422p10le", 66),
            ("yuv444p", 45),
            ("yuv444p10le", 90),
            ("rgba", 60),
        ] {
            let planes = Planes::parse(format, "left").unwrap();
            assert_eq!(planes.len(UVec2::new(5, 3)), Some(bytes), "{format}");
            assert_eq!(planes.shift, if format == "p010le" { 6 } else { 0 });
            assert!(planes.len(UVec2::splat(u32::MAX)).is_none());
        }
        assert!(Planes::parse("yuva420p", "center").is_none());
    }

    #[test]
    fn a_full_header_queue_does_not_truncate_small_frames() {
        let (tx, rx) = bounded(0);
        let line = b"[Parsed_showinfo_1 @ 0x12] n: 0 pts: 0 fmt:rgba s:1x1 i:P\n";
        let reader = std::thread::spawn(move || headers(&line.repeat(512)[..], tx));
        assert_eq!(rx.iter().count(), 512);
        assert!(reader.join().unwrap().is_empty());
    }

    #[test]
    fn color_metadata_follows_each_frame_even_across_side_data() {
        let (tx, rx) = bounded(2);
        let log = concat!(
            "[Parsed_showinfo_1 @ 0x12] n: 0 pts: 0 fmt:p010le cl:left sar:1/1 s:5x3 i:P\n",
            "[Parsed_showinfo_1 @ 0x12] side data\n",
            "[Parsed_showinfo_1 @ 0x12] color_range:pc color_space:bt2020nc\n",
            "[Parsed_showinfo_1 @ 0x12] n: 1 pts: 1 fmt:yuv422p cl:center sar:1/1 s:5x3 i:P\n",
            "[Parsed_showinfo_1 @ 0x12] color_range:tv color_space:bt709\n",
        );
        headers(log.as_bytes(), tx);
        let first = rx.recv().unwrap().planes;
        assert_eq!(
            (first.kr, first.kb, first.origin, first.full),
            (0.2627, 0.0593, [0., 0.5], 1)
        );
        let second = rx.recv().unwrap().planes;
        assert_eq!(
            (second.kr, second.kb, second.origin, second.full),
            (0.2126, 0.0722, [0.5, 0.], 0)
        );
    }

    #[test]
    fn reads_presentation_timestamps_and_dimensions_after_rotation() {
        let (tx, rx) = bounded(3);
        let log = concat!(
            "[Parsed_showinfo_1 @ 0x12] n: 0 pts: -10000 fmt:rgba sar:1/1 s:320x180 i:P\n",
            "[Parsed_showinfo_1 @ 0x12] n: 1 pts: 3000000 fmt:rgba sar:1/1 s:181x321 i:P\n",
        );
        headers(log.as_bytes(), tx);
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
