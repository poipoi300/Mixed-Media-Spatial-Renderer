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
// Bound the CPU allocation independently of a GPU storage binding. Allows
// an 8192-square RGBA poster or a stream that grows past its probed size.
pub const MAX_RGBA_BYTES: usize = 512 * 1024 * 1024;

/// The rawvideo encoder fixes its pixel format and colorimetry at startup.
/// Convert subsequent changes before showinfo so only dimensions and PTS
/// have to travel through stderr.
#[derive(Clone, Debug, PartialEq)]
pub struct Native {
    pub planes: Planes,
    output: String,
}

impl Native {
    pub fn new(
        fmt: &str,
        location: &str,
        range: &str,
        space: &str,
        chroma: Chroma,
    ) -> Option<Self> {
        let mut planes = Planes::parse(fmt, location)?;
        if planes.depth == 0 || !planes.color(range, space) {
            return None;
        }
        let matrix = match space {
            "bt2020nc" => "bt2020",
            "bt709" | "smpte240m" => space,
            _ => "bt601",
        };
        let range = if planes.full == 1 { "pc" } else { "tv" };
        if let Some(origin) = chroma {
            planes.origin = origin.map(|c| c as f32 / 256.);
        }
        let [x, y] = planes.origin.map(|c| (256. * c) as i32);
        let input = input_chroma(chroma);
        // Pin the *output* colorimetry only. swscale passes matching
        // frames through, including 10-bit and interleaved formats.
        let output = format!("out_color_matrix={matrix}:out_range={range}:out_h_chr_pos={x}:out_v_chr_pos={y}{input},format={fmt}");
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

pub const VERSION_NOTICE: &str = "Videos need FFmpeg 4.4 or newer";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ffmpeg {
    Current,
    Vsync,
    TooOld,
}

static FFMPEG: std::sync::Mutex<Option<Ffmpeg>> = std::sync::Mutex::new(None);

pub fn forget_ffmpeg() {
    *FFMPEG.lock().unwrap() = None;
}

fn legacy_ffmpeg(version: &str) -> Ffmpeg {
    // Distributions may prefix the release with n or append a package
    // revision. Do not reject development snapshots without a release tag.
    let release = version.split_whitespace().nth(2).and_then(|s| {
        let (major, tail) = s.trim_start_matches('n').split_once('.')?;
        let minor = tail.split(|c: char| !c.is_ascii_digit()).next()?;
        Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
    });
    match release {
        Some(v) if v < (4, 4) => Ffmpeg::TooOld,
        Some(v) if v < (5, 1) => Ffmpeg::Vsync,
        _ => Ffmpeg::Current,
    }
}

/// Cache only successful answers. A failed launch or timeout is transient,
/// and a new installation may appear while the viewer is running.
pub(crate) fn passthrough_args() -> [&'static str; 2] {
    let cached = *FFMPEG.lock().unwrap();
    let installed = cached.or_else(|| {
        let mut command = Command::new("ffmpeg");
        command.arg("-version");
        let deadline = Instant::now() + Duration::from_secs(5);
        let output = crate::ffmpeg_pipe::run_command_bounded(command, 512, deadline).ok()?;
        if !output.status.success() || output.stdout.is_empty() {
            return None;
        }
        let version = legacy_ffmpeg(&String::from_utf8_lossy(&output.stdout));
        *FFMPEG.lock().unwrap() = Some(version);
        Some(version)
    });
    match installed {
        Some(Ffmpeg::Vsync | Ffmpeg::TooOld) => ["-vsync", "0"],
        _ => ["-fps_mode", "passthrough"],
    }
}

pub fn outdated_ffmpeg() -> bool {
    *FFMPEG.lock().unwrap() == Some(Ffmpeg::TooOld)
}

pub fn rgba_bytes(size: UVec2) -> Option<usize> {
    let pixels = u64::from(size.x) * u64::from(size.y);
    (size.min_element() > 0 && pixels <= (isize::MAX / 4) as u64).then(|| pixels as usize * 4)
}

/// The coefficients and layout travel with each frame, including after
/// a filter graph reinitialization. Sample depth is zero for RGBA.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Planes {
    pub subsample: [u32; 2],
    pub depth: u32,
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
            "nv12" | "p010le" | "p012le" | "yuv420p" | "yuvj420p" | "yuv420p10le"
            | "yuv420p12le" => [2, 2],
            "yuv422p" | "yuvj422p" | "yuv422p10le" | "yuv422p12le" => [2, 1],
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
            depth: if fmt.ends_with("12le") {
                12
            } else if fmt.ends_with("10le") {
                10
            } else {
                8
            },
            interleaved: u32::from(matches!(fmt, "nv12" | "p010le" | "p012le")),
            origin: [
                if left || subsample[0] == 1 { 0.0 } else { 0.5 },
                if subsample[1] == 1 { 0.0 } else { y },
            ],
            shift: match fmt {
                "p010le" => 6,
                "p012le" => 4,
                _ => 0,
            },
            full: u32::from(fmt.starts_with("yuvj")),
            kr: 0.299,
            kb: 0.114,
        })
    }

    pub fn color(&mut self, range: &str, space: &str) -> bool {
        match range {
            "pc" | "jpeg" | "full" => self.full = 1,
            // FFmpeg always expands yuvj formats as full range, even when tagged tv.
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
        if self.depth == 0 {
            return rgba_bytes(size);
        }
        let w = u64::from(size.x);
        let h = u64::from(size.y);
        if size.min_element() == 0 || w * h > isize::MAX as u64 / 6 {
            return None;
        }
        let c = w.div_ceil(self.subsample[0].into()) * h.div_ceil(self.subsample[1].into());
        let len = (w * h + 2 * c) * u64::from(self.depth.div_ceil(8));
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

    fn can_read(self, size: UVec2) -> bool {
        if self.planes.depth == 0 {
            rgba_bytes(size).is_some_and(|n| n <= MAX_RGBA_BYTES)
        } else {
            self.fits(size)
        }
    }

    fn frame(self, displayed: UVec2, mut bytes: Vec<u8>) -> Frame {
        let size = video_extent(displayed, self.side);
        let source = if self.fits(displayed) {
            displayed
        } else {
            // The native decoder is restarted as RGBA before this point.
            debug_assert_eq!(self.planes.depth, 0);
            bytes = crate::media_decode::DecodedImage::video(displayed, bytes, self.side).rgba;
            size
        };
        Frame {
            displayed,
            source,
            size,
            planes: self.planes,
            bytes,
            cpu_mips: false,
        }
    }
}

/// Position of the first chroma sample of the displayed picture, in 1/256
/// luma pixel units. FFmpeg has to be told: autorotation changes the grid but
/// keeps the coded location tag, and the default is not the coded location
/// for an unrotated picture either.
pub type Chroma = Option<[i32; 2]>;

pub fn rotated_chroma(
    fmt: &str,
    location: &str,
    size: UVec2,
    angle: Option<f64>,
    matrix: Option<&str>,
) -> Chroma {
    if !fmt.contains("420") && !matches!(fmt, "nv12" | "p010le" | "p012le") {
        return None;
    }
    let coded = Planes::parse("yuv420p", location)?
        .origin
        .map(|c| (c * 256.) as i32);
    let [x, y] = coded;
    // On an odd axis the last chroma sample starts on the final luma
    // pixel. On an even axis a one-pixel offset remains after reflection.
    let reflect = |n: u32, c: i32| (n.saturating_sub(1) % 2) as i32 * 256 - c;
    // FFprobe prints the two source axes as rows. The angle alone
    // cannot distinguish a mirrored image from a plain rotation.
    if let Some(matrix) = matrix {
        let mut coefficients = matrix
            .lines()
            .filter_map(|row| row.split_once(':'))
            .flat_map(|(_, numbers)| numbers.split_whitespace());
        let mut next = || coefficients.next()?.parse::<i32>().ok();
        if let (Some(a), Some(b), _, Some(c), Some(d)) = (next(), next(), next(), next(), next()) {
            let axis = |horizontal: i32, vertical: i32| {
                if horizontal.unsigned_abs() > vertical.unsigned_abs() {
                    if horizontal < 0 {
                        reflect(size.x, x)
                    } else {
                        x
                    }
                } else if vertical < 0 {
                    reflect(size.y, y)
                } else {
                    y
                }
            };
            return Some([axis(a, c), axis(b, d)]);
        }
    }
    match (angle.unwrap_or(0.).round() as i32).rem_euclid(360) {
        0 => Some(coded),
        90 => Some([y, reflect(size.x, x)]),
        180 => Some([reflect(size.x, x), reflect(size.y, y)]),
        270 => Some([reflect(size.y, y), x]),
        _ => None,
    }
}

pub fn input_chroma(chroma: Chroma) -> String {
    chroma.map_or_else(String::new, |[x, y]| {
        format!(":in_h_chr_pos={x}:in_v_chr_pos={y}")
    })
}

pub fn output_filter(native: Option<&Native>, chroma: Chroma) -> String {
    let filter = match native {
        Some(native) => format!("scale=iw:ih:{}", native.output),
        None => rgba_filter(chroma),
    };
    format!("{filter},showinfo=checksum=0")
}

/// One step, for frames that have to keep up with playback.
fn rgba_filter(chroma: Chroma) -> String {
    format!(
        "scale=iw:ih:flags={CHROMA_FILTER}{},format=rgba",
        input_chroma(chroma)
    )
}

/// Going straight to RGBA, FFmpeg 6.1 blends two chroma rows evenly or not at
/// all, which is wrong for a sample between them. Bringing chroma to full
/// size first blends them exactly in every version; 16 bits keep that exact.
/// It takes tens of milliseconds for a 4K frame, so playback goes without.
pub fn poster_filter(chroma: Chroma) -> String {
    let full_chroma = chroma.map_or_else(String::new, |_| {
        format!(
            "scale=iw:ih:flags={CHROMA_FILTER}{},format=yuv444p16le|yuva444p16le,",
            input_chroma(chroma)
        )
    });
    full_chroma + &rgba_filter(None)
}

#[derive(Debug)]
pub struct Frame {
    /// Original post-rotation geometry, even after a CPU reduction.
    pub displayed: UVec2,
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
            displayed: size,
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
            if !layout.can_read(meta.size) {
                return Err(invalid());
            }
            let planes = layout.planes;
            let len = planes.len(meta.size).ok_or_else(invalid)?;
            let mut bytes = vec![0; len];
            bytes[0] = first[0];
            stdout.read_exact(&mut bytes[1..]).map_err(|_| invalid())?;
            Ok(map(layout.frame(meta.size, bytes), meta.pts))
        },
        move |stderr| headers(stderr, tx),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_playback_requires_noautoscale_even_with_legacy_vsync() {
        for version in ["4.3.7-ubuntu", "n4.3", "3.4.9"] {
            assert_eq!(
                legacy_ffmpeg(&format!("ffmpeg version {version} Copyright")),
                Ffmpeg::TooOld
            );
        }
        for version in ["4.4", "n4.4.4-arch", "5.0"] {
            assert_eq!(
                legacy_ffmpeg(&format!("ffmpeg version {version} Copyright")),
                Ffmpeg::Vsync
            );
        }
    }

    #[test]
    fn video_requires_a_known_old_version_to_use_vsync() {
        for version in ["", "git-2025", "5.1", "n9.1"] {
            assert_eq!(
                legacy_ffmpeg(&format!("ffmpeg version {version} Copyright")),
                Ffmpeg::Current
            );
        }
    }

    #[test]
    fn oversized_video_frames_are_reduced_in_linear_light_after_the_pipe() {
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
        let large = UVec2::splat(8192);
        let rgba = Layout::new(Planes::default(), 1024, large, MAX_FRAME_BYTES);
        assert!(rgba.can_read(large));
        assert!(!rgba.fits(large));
        assert!(!rgba.can_read(UVec2::splat(u32::MAX)));
        assert_eq!(
            poster_filter(None),
            format!("scale=iw:ih:flags={CHROMA_FILTER},format=rgba")
        );
        let layout = Layout::new(Planes::default(), 1, UVec2::ONE, 8);
        let frame = layout.frame(UVec2::new(2, 1), vec![0, 0, 0, 255, 255, 255, 255, 255]);
        assert_eq!(frame.bytes, [188, 188, 188, 255]);
        assert_eq!(frame.displayed, UVec2::new(2, 1));
        assert_eq!(frame.source, UVec2::ONE);
        assert!(!Layout::new(Planes::default(), 1024, UVec2::ONE, 128 << 20)
            .fits(UVec2::splat(u32::MAX)));
    }

    #[test]
    fn native_planes_keep_odd_chroma_rows_and_word_alignment() {
        for (format, bytes) in [
            ("nv12", 27),
            ("p010le", 54),
            ("p012le", 54),
            ("yuv420p12le", 54),
            ("yuv422p12le", 66),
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
            assert_eq!(
                planes.shift,
                match format {
                    "p010le" => 6,
                    "p012le" => 4,
                    _ => 0,
                }
            );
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
        let native = Native::new("yuv420p", "left", "tv", "smpte170m", None).unwrap();
        let filter = output_filter(Some(&native), None);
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
        let native = Native::new("p010le", "left", "pc", "smpte240m", None).unwrap();
        assert_eq!(
            (native.planes.kr, native.planes.kb, native.planes.full),
            (0.212, 0.087, 1)
        );
        for matrix in ["bt2020c", "fcc"] {
            assert!(Native::new("yuv422p", "center", "tv", matrix, None).is_none());
        }
    }

    #[test]
    fn video_chroma_rotates_with_the_luma_grid() {
        let origin = |size, angle| rotated_chroma("yuv420p", "left", size, Some(angle), None);
        let size = UVec2::new(320, 180);
        for (angle, expected) in [(90., [128, 256]), (180., [256, 128]), (-90., [128, 0])] {
            let chroma = origin(size, angle);
            assert_eq!(chroma, Some(expected));
            let native = Native::new("yuv420p", "left", "tv", "bt709", chroma).unwrap();
            assert_eq!(native.planes.origin, expected.map(|c| c as f32 / 256.));
            for filter in [poster_filter(chroma), rgba_filter(chroma)] {
                assert!(filter.contains(&input_chroma(chroma)));
            }
        }
        assert_eq!(origin(UVec2::new(321, 181), 90.), Some([128, 0]));
        assert_eq!(
            rotated_chroma("yuv420p", "left", size, None, None),
            Some([0, 128])
        );
    }

    #[test]
    fn video_jpeg_formats_override_a_limited_range_tag() {
        for fmt in ["yuvj420p", "yuvj422p", "yuvj444p"] {
            let native = Native::new(fmt, "left", "tv", "unknown", None).unwrap();
            assert_eq!(native.planes.full, 1);
            assert!(native.output.contains("out_range=pc"));
        }
    }

    #[test]
    fn untagged_video_uses_the_ffmpeg_yuv_defaults() {
        for matrix in ["", "unknown", "unspecified"] {
            let native = Native::new("yuv420p", "left", "", matrix, None).unwrap();
            assert_eq!(
                native,
                Native::new("yuv420p", "left", "tv", "smpte170m", None).unwrap()
            );
            assert_eq!(
                Native::new("yuvj420p", "left", "", matrix, None)
                    .unwrap()
                    .planes
                    .full,
                1
            );
            assert_eq!(
                Native::new("yuv420p", "left", "pc", matrix, None)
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
