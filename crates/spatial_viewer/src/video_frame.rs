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

/// The rawvideo encoder fixes its pixel format and colorimetry at startup.
/// Convert subsequent changes before showinfo so only dimensions and PTS
/// have to travel through stderr.
#[derive(Clone, Debug, PartialEq)]
pub struct Native {
    pub planes: Planes,
    output: String,
}

impl Native {
    pub fn new(fmt: &str, location: &str, range: &str, space: &str) -> Option<Self> {
        let mut planes = Planes::parse(fmt, location)?;
        if planes.bytes == 0 || !planes.color(range, space) {
            return None;
        }
        let matrix = match space {
            "bt2020nc" => "bt2020",
            "bt709" | "smpte240m" => space,
            _ => "bt601",
        };
        let range = if planes.full == 1 { "pc" } else { "tv" };
        let [x, y] = planes.origin.map(|c| (256. * c) as u32);
        // Pin the *output* colorimetry only. swscale passes matching
        // frames through, including 10-bit and interleaved formats.
        let output = format!("out_color_matrix={matrix}:out_range={range}:out_h_chr_pos={x}:out_v_chr_pos={y},format={fmt}");
        Some(Self { planes, output })
    }
}

/// Match the shader's chroma interpolation wherever CPU consumers need RGBA.
pub const RGBA_THREADS: &str = "4";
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
    (size.min_element() > 0 && pixels <= (isize::MAX / 4) as u64).then(|| pixels as usize * 4)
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

    pub fn color(&mut self, range: &str, space: &str) -> bool {
        match range {
            "pc" | "jpeg" | "full" => self.full = 1,
            "tv" | "mpeg" | "limited" => self.full = 0,
            _ => {}
        }
        (self.kr, self.kb) = match space {
            "bt709" => (0.2126, 0.0722),
            "bt2020nc" => (0.2627, 0.0593),
            "smpte240m" => (0.212, 0.087),
            // Match swscale's default for untagged YUV, including x264.
            "bt470bg" | "smpte170m" | "bt601" | "" | "unknown" | "unspecified" => (0.299, 0.114),
            _ => return false,
        };
        true
    }

    pub fn len(self, size: UVec2) -> Option<usize> {
        if self.bytes == 0 {
            return rgba_bytes(size);
        }
        let w = u64::from(size.x);
        let h = u64::from(size.y);
        if size.min_element() == 0 || w * h > isize::MAX as u64 / 6 {
            return None;
        }
        let c = w.div_ceil(self.subsample[0].into()) * h.div_ceil(self.subsample[1].into());
        let len = (w * h + 2 * c) * u64::from(self.bytes);
        Some(len as usize)
    }
}

/// An output pipe is bounded even if the file reports bogus dimensions.
/// The probe can raise the normal safety ceiling only as far as the actual
/// device permits. A stream can also change dimensions after a seek.
#[derive(Clone, Copy)]
pub struct Layout {
    pub planes: Planes,
    pub side: u32,
    pub limit: usize,
}

impl Layout {
    pub fn new(planes: Planes, side: u32, probed: UVec2, storage: usize) -> Self {
        let bytes = planes.len(probed).unwrap_or_default().saturating_add(4);
        Self {
            planes,
            side,
            limit: MAX_FRAME_BYTES.max(bytes).min(storage),
        }
    }

    pub fn fits(self, size: UVec2) -> bool {
        let output = video_extent(size, self.side);
        self.planes
            .len(size)
            .is_some_and(|n| n <= self.limit.saturating_sub(4))
            && size.y <= 65535 * 8
            && (size == output || u64::from(output.x) * u64::from(size.y) * 16 <= self.limit as u64)
    }

    /// Keep native rows when they fit. Evaluate the same bounds inside
    /// FFmpeg so even a mid-stream size change is handled before the pipe.
    fn scale(self) -> String {
        let Self {
            planes,
            side,
            limit,
        } = self;
        let bytes = if planes.bytes == 0 {
            "iw*ih*4".to_owned()
        } else {
            let [x, y] = planes.subsample;
            format!("(iw*ih+2*ceil(iw/{x})*ceil(ih/{y}))*{}", planes.bytes)
        };
        let ratio = format!("min(1,{side}/max(iw,ih))");
        let width = format!("max(1,round(iw*{ratio}))");
        let height = format!("max(1,round(ih*{ratio}))");
        let too_large = format!(
            "gt({bytes},{})+gt(ih,524280)+gt(max(iw,ih),{side})*gt({width}*ih*16,{limit})",
            limit - 4
        );
        format!("scale=w='if({too_large},{width},iw)':h='if({too_large},{height},ih)'")
    }

    fn rgba_filter(self) -> String {
        // Explicit conversion keeps FFmpeg from moving format=rgba ahead
        // of autorotation, which would shift subsampled chroma at edges.
        format!(
            "scale=iw:ih:flags={CHROMA_FILTER},format=rgba,{}:flags=lanczos+accurate_rnd+full_chroma_int:gamma=1,format=rgba",
            self.scale()
        )
    }

    pub fn filter(self, native: Option<&Native>) -> String {
        let output = match native {
            Some(native) => format!("{}:{}", self.scale(), native.output),
            None => self.rgba_filter(),
        };
        format!("{output},showinfo=checksum=0")
    }
}

pub fn poster_filter(side: u32) -> String {
    Layout::new(Planes::default(), side, UVec2::ZERO, MAX_FRAME_BYTES).rgba_filter()
}

#[derive(Debug)]
pub struct Frame {
    pub source: UVec2,
    pub size: UVec2,
    pub planes: Planes,
    pub bytes: Vec<u8>,
    pub cpu_mips: bool,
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
            cpu_mips: false,
        }
    }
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
    Some(Header { size, pts })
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
        if line.contains("[Parsed_showinfo_") {
            if let Some(meta) = header(&line) {
                if tx.send(meta).is_err() {
                    break;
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
    layout: Layout,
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
            if !layout.fits(meta.size) {
                return Err(invalid());
            }
            let planes = layout.planes;
            let len = planes.len(meta.size).ok_or_else(invalid)?;
            let mut bytes = vec![0; len];
            bytes[0] = first[0];
            stdout.read_exact(&mut bytes[1..]).map_err(|_| invalid())?;
            let size = video_extent(meta.size, layout.side);
            Ok(map(
                Frame {
                    source: meta.size,
                    size,
                    planes,
                    bytes,
                    cpu_mips: false,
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
    fn large_frames_follow_actual_binding_limits_and_scale_before_the_pipe() {
        for (fmt, size) in [
            ("yuv420p10le", UVec2::splat(8192)),
            ("yuv444p10le", UVec2::new(7680, 4320)),
            ("rgba", UVec2::new(8192, 4320)),
        ] {
            let planes = Planes::parse(fmt, "left").unwrap();
            let small = Layout::new(planes, 1024, size, 128 << 20);
            assert!(!small.fits(size));
            assert!(small.fits(video_extent(size, 1024)));
            assert!(Layout::new(planes, 1024, size, 256 << 20).fits(size));
            assert!(!Layout::new(planes, 1024, UVec2::ZERO, 256 << 20).fits(size));
        }
        assert!(poster_filter(1024).contains("gt(iw*ih*4,134217724)"));
        assert!(!Layout::new(Planes::default(), 1024, UVec2::ONE, 128 << 20)
            .fits(UVec2::splat(u32::MAX)));
    }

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
    fn pinned_stream_ignores_midstream_color_and_pixel_format_changes() {
        let native = Native::new("yuv420p", "left", "tv", "smpte170m").unwrap();
        let filter =
            Layout::new(native.planes, 1024, UVec2::ONE, MAX_FRAME_BYTES).filter(Some(&native));
        assert!(filter.contains("out_color_matrix=bt601:out_range=tv"));
        assert!(filter.ends_with(",format=yuv420p,showinfo=checksum=0"));
        let (tx, rx) = bounded(2);
        let log = concat!(
            "[Parsed_showinfo_1 @ 0x12] n: 0 pts: 0 fmt:yuv420p s:64x48 i:P\n",
            "[Parsed_showinfo_1 @ 0x12] color_range:tv [h264] damaged slice\n",
            "[Parsed_showinfo_1 @ 0x12] n: 1 pts: 1 fmt:yuv420p10le s:64x48 i:P\n",
            "[Parsed_showinfo_1 @ 0x12] color_range:pc color_space:bt709\n",
        );
        headers(log.as_bytes(), tx);
        assert_eq!(
            rx.iter()
                .map(|meta| native.planes.len(meta.size))
                .collect::<Vec<_>>(),
            [Some(4608); 2]
        );
    }

    #[test]
    fn native_matrices_include_smpte240m_and_reject_unhandled_colorimetry() {
        let native = Native::new("p010le", "left", "pc", "smpte240m").unwrap();
        assert_eq!(
            (native.planes.kr, native.planes.kb, native.planes.full),
            (0.212, 0.087, 1)
        );
        for matrix in ["bt2020c", "fcc"] {
            assert!(Native::new("yuv422p", "center", "tv", matrix).is_none());
        }
    }

    #[test]
    fn untagged_video_uses_the_ffmpeg_yuv_defaults() {
        for matrix in ["", "unknown", "unspecified"] {
            let native = Native::new("yuv420p", "left", "", matrix).unwrap();
            assert_eq!(
                native,
                Native::new("yuv420p", "left", "tv", "smpte170m").unwrap()
            );
            assert_eq!(
                Native::new("yuvj420p", "left", "", matrix)
                    .unwrap()
                    .planes
                    .full,
                1
            );
            assert_eq!(
                Native::new("yuv420p", "left", "pc", matrix)
                    .unwrap()
                    .planes
                    .full,
                1
            );
        }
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
        for size in [UVec2::ZERO, UVec2::splat(u32::MAX)] {
            assert!(rgba_bytes(size).is_none());
        }
    }
}
