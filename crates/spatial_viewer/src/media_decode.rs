use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use bevy::{
    asset::RenderAssetUsages,
    image::{ImageAddressMode, ImageFilterMode, ImageSampler, ImageSamplerDescriptor},
    math::URect,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};
use image::error::{DecodingError, ImageError};
#[cfg(test)]
use image::Rgba;
use image::{DynamicImage, ImageFormat, ImageReader, RgbImage, RgbaImage};
use intel_tex_2::{bc1, bc7, RgbaSurface};
use spatial_api::MediaInput;

use crate::ffmpeg_pipe::{run_command_bounded, CommandTimedOut};

/// Default ceiling on the rate a video plays at; a source slower than this
/// plays at its native rate.
pub const DEFAULT_MAX_VIDEO_FPS: f32 = 60.0;

/// Total wall-clock budget for decoding one video still frame (covering both
/// the sought decode and, when that fails without timing out, the fallback to
/// the first frame).
pub const VIDEO_STILL_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(all(test, unix))]
struct VideoStillTestOverride {
    program: OsString,
    timeout: Duration,
}

#[cfg(all(test, unix))]
static VIDEO_STILL_OVERRIDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(all(test, unix))]
static VIDEO_STILL_OVERRIDE: std::sync::RwLock<Option<VideoStillTestOverride>> =
    std::sync::RwLock::new(None);

/// Scoped test-only override for the ffmpeg program and timeout used by
/// [`decode_video_still`]. Serializes caller tests that install an override so
/// background worker threads (image loader, tile loaders, Image Morph) observe
/// the stand-in without mutating process-global `PATH`. Direct unit tests in
/// `media_decode` call `decode_video_still_with` instead so they run in
/// parallel without consulting this override.
#[cfg(all(test, unix))]
pub(crate) struct VideoStillFfmpegGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(all(test, unix))]
impl VideoStillFfmpegGuard {
    pub(crate) fn new(program: impl Into<OsString>, timeout: Duration) -> Self {
        let lock = VIDEO_STILL_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut slot = VIDEO_STILL_OVERRIDE
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(VideoStillTestOverride {
            program: program.into(),
            timeout,
        });
        Self { _lock: lock }
    }
}

#[cfg(all(test, unix))]
impl Drop for VideoStillFfmpegGuard {
    fn drop(&mut self) {
        let mut slot = VIDEO_STILL_OVERRIDE
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = None;
    }
}

/// Stands in for an ffmpeg that fails once `cancel` was given up part way.
#[cfg(all(test, unix))]
pub(crate) fn ffmpeg_cancelled_part_way(
    folder: &Path,
    cancel: &crate::background_work::CancelToken,
) -> VideoStillFfmpegGuard {
    let (script, started, go) = (
        folder.join("ffmpeg.sh"),
        folder.join("started"),
        folder.join("go"),
    );
    let run = format!(
        "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\nexit 1\n",
        started.display(),
        go.display()
    );
    crate::ffmpeg_pipe::test_support::write_script(&script, &run);
    let cancel = cancel.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + crate::test_fixtures::TEST_HANG_TIMEOUT;
        while !started.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel();
        std::fs::write(go, b"").unwrap();
    });
    VideoStillFfmpegGuard::new(script, crate::test_fixtures::TEST_HANG_TIMEOUT)
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub side: u32,
    pub rgba: Vec<u8>,
    /// Picture bounds in the decoded buffer. Stills may have a square canvas.
    pub content: URect,
    /// Original dimensions after autorotation. Video rows are tightly packed.
    pub video_size: Option<UVec2>,
}

impl DecodedImage {
    pub fn full(side: u32, rgba: Vec<u8>) -> Self {
        Self {
            side,
            rgba,
            content: URect::new(0, 0, side, side),
            video_size: None,
        }
    }

    pub fn video(size: UVec2, rgba: Vec<u8>, limit: u32) -> Self {
        let output = video_extent(size, limit);
        let rgba = if output == size {
            rgba
        } else {
            let mut pixels = vec![0; output.x as usize * output.y as usize * 4];
            resample_video(&rgba, size, output, &mut pixels);
            pixels
        };
        Self {
            side: output.max_element(),
            rgba,
            content: URect::from_corners(UVec2::ZERO, output),
            video_size: Some(size),
        }
    }

    pub fn stride(&self) -> usize {
        (if self.video_size.is_some() {
            self.content.width()
        } else {
            self.side
        }) as usize
            * 4
    }
}

// Cap auxiliary workers across all posters and players. A decoder never
// waits for another decoder and can always process a band on its own.
fn resample_video(src: &[u8], source: UVec2, size: UVec2, dst: &mut [u8]) {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        LazyLock,
    };
    static SPARE: LazyLock<AtomicUsize> = LazyLock::new(|| {
        AtomicUsize::new(std::thread::available_parallelism().map_or(0, |n| n.get() - 1))
    });
    // Small mips cost less than starting a thread. One worker per 64 Ki
    // source pixels, up to eight including the caller, amortizes startup.
    let extra = (src.len() / (4 * 65536)).saturating_sub(1).min(7);
    let borrowed = if extra == 0 {
        0
    } else {
        SPARE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(extra))
            })
            .unwrap()
            .min(extra)
    };
    spatial_api::resample::downsample_rgba8_linear_antiring_parallel_into(
        src,
        source.x,
        source.y,
        size.x,
        size.y,
        dst,
        borrowed + 1,
    );
    if borrowed > 0 {
        SPARE.fetch_add(borrowed, Ordering::Relaxed);
    }
}

pub(crate) fn video_mips(mut pixels: Vec<u8>, mut size: UVec2) -> (Vec<u8>, u32) {
    let levels = hero_mip_level_count(size.x, size.y);
    pixels
        .reserve_exact(BillboardTextureFormat::Rgba8.surface_bytes(size.x, size.y) - pixels.len());
    let mut start = 0;
    for _ in 1..levels {
        let next = (size / 2).max(UVec2::ONE);
        let offset = pixels.len();
        pixels.resize(offset + next.x as usize * next.y as usize * 4, 0);
        let (prev, dst) = pixels.split_at_mut(offset);
        resample_video(&prev[start..], size, next, dst);
        (size, start) = (next, offset);
    }
    (pixels, levels)
}

pub fn video_extent(size: UVec2, limit: u32) -> UVec2 {
    spatial_api::resample::fit_dimensions_in_cap(size.x, size.y, video_decode_side(limit)).into()
}

pub(crate) fn atlas_content_geometry(
    decoded: &DecodedImage,
    source_size: Option<UVec2>,
) -> (URect, UVec2) {
    let size = decoded
        .video_size
        .or(source_size)
        .filter(|s| s.min_element() > 0);
    (decoded.content, size.unwrap_or(decoded.content.size()))
}

/// Texel side of a block-compressed format's block. BC7 encodes 4x4 texels
/// into 16 bytes, so every compressed surface's dimensions must be a
/// multiple of this.
pub const TEXTURE_BLOCK_SIDE: u32 = 4;

/// Edge length of one Tier-0 base atlas tile, in texels.
pub const BASE_TILE_SIDE: u32 = 128;

/// Number of mip levels per Tier-0 tile: 128 -> 64 -> 32 -> 16 -> 8 -> 4.
/// Stopping at 4x4 lands on an exact 1x1 BC1 block boundary, preventing any
/// cross-tile bleed inside a packed Texture2DArray layer.
pub const BASE_TILE_MIP_LEVELS: u32 = 6;

/// Contiguous byte size of all 6 BC1 mip levels for one 128x128 tile
/// (`8192 + 2048 + 512 + 128 + 32 + 8`).
pub const BASE_TILE_BC1_BYTES: usize = 10_920;

/// Contiguous byte size of all 6 RGBA8 fallback mip levels for one 128x128 tile.
pub const BASE_TILE_RGBA8_BYTES: usize = 87_360;

/// Edge length of one Tier-1 mid atlas tile, in texels.
pub const MID_TILE_SIDE: u32 = 512;

/// Number of mip levels per Tier-1 mid tile: 512 -> 256 -> 128 -> 64 -> 32 ->
/// 16 -> 8 -> 4. Stopping at 4x4 lands on an exact 1x1 BC7 block boundary,
/// preventing cross-tile bleed inside a packed Texture2DArray layer.
pub const MID_TILE_MIP_LEVELS: u32 = 8;

/// Contiguous byte size of all 8 BC7 mip levels for one 512x512 tile
/// (`262144 + 65536 + 16384 + 4096 + 1024 + 256 + 64 + 16`).
pub const MID_TILE_BC7_BYTES: usize = 349_520;

/// Contiguous byte size of all 8 RGBA8 fallback mip levels for one 512x512 tile.
pub const MID_TILE_RGBA8_BYTES: usize = 1_398_080;

/// Alpha threshold matching `AlphaMode::Mask(0.05)` (`0.05 * 255 = 12.75`).
pub const BASE_TILE_ALPHA_CUTOFF: u8 = 13;

/// Effective Hero max texture side combining the user cap (`controls_max_side`,
/// where `0` = uncapped source resolution) with the negotiated device ceiling
/// (`device_max_side`, where `0` = unspecified).
#[inline]
pub const fn effective_hero_side_cap(controls_max_side: u32, device_max_side: u32) -> u32 {
    match (controls_max_side, device_max_side) {
        (0, device) => device,
        (controls, 0) => controls,
        (controls, device) => {
            if controls < device {
                controls
            } else {
                device
            }
        }
    }
}

/// One encoded Tier-1 mid atlas tile with all 8 linear-light mip levels
/// (`512 -> 4`) packed contiguously for direct `RenderQueue::write_texture` /
/// staging-ring subrect upload. Strictly VRAM-resident (never written to disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedMidTile {
    /// Source content dimensions before stretching into the 512x512 tile, used
    /// to size the instanced billboard quad with its true aspect ratio.
    pub source_size: UVec2,
    /// Mean color of the coarsest 4x4 mip.
    pub avg_rgba: [u8; 4],
    /// Whether the tile carries transparent cutout pixels (`alpha < 13`).
    pub has_alpha: bool,
    /// `true` for BC7 (`Bc7RgbaUnormSrgb`, 349_520 B); `false` for uncompressed
    /// RGBA8 fallback (`1_398_080 B`) on devices without `TEXTURE_COMPRESSION_BC`.
    pub bc7: bool,
    /// Contiguous mip payloads ordered mip 0 (`512x512`) .. mip 7 (`4x4`).
    pub mips: Vec<u8>,
}

impl EncodedMidTile {
    pub const fn expected_byte_len(bc7: bool) -> usize {
        if bc7 {
            MID_TILE_BC7_BYTES
        } else {
            MID_TILE_RGBA8_BYTES
        }
    }
}

/// Texel width/height of `mip` (`0..MID_TILE_MIP_LEVELS`) for one mid tile.
#[inline]
pub const fn mid_tile_mip_side(mip: u32) -> u32 {
    MID_TILE_SIDE >> mip
}

/// `(byte_offset, byte_len)` of `mip` (`0..MID_TILE_MIP_LEVELS`) inside an
/// [`EncodedMidTile::mips`] buffer.
pub const fn mid_tile_mip_byte_range(mip: u32, bc7: bool) -> (usize, usize) {
    let mut offset = 0usize;
    let mut level = 0u32;
    while level < mip {
        let side = mid_tile_mip_side(level) as usize;
        offset += if bc7 {
            (side / 4) * (side / 4) * 16
        } else {
            side * side * 4
        };
        level += 1;
    }
    let side = mid_tile_mip_side(mip) as usize;
    let len = if bc7 {
        (side / 4) * (side / 4) * 16
    } else {
        side * side * 4
    };
    (offset, len)
}

/// One encoded Tier-0 base atlas tile with all 6 mip levels (`128 -> 4`)
/// packed contiguously for direct `RenderQueue::write_texture` subrect upload
/// or zstd compression into the single-file disk cache.
#[derive(Debug, Clone)]
pub struct EncodedBaseTile {
    /// Source content dimensions before stretching into the 128x128 tile, used
    /// to size the instanced billboard quad with its true aspect ratio.
    pub source_size: UVec2,
    /// Mean color of the coarsest 4x4 mip, packed into the GPU instance buffer
    /// as an instant color fallback.
    pub avg_rgba: [u8; 4],
    /// Whether the tile carries transparent cutout pixels (`alpha < 13`).
    pub has_alpha: bool,
    /// `true` for BC1 (`Bc1RgbaUnormSrgb`, 10_920 B); `false` for uncompressed
    /// RGBA8 fallback (`87_360 B`) on devices without `TEXTURE_COMPRESSION_BC`.
    pub bc1: bool,
    /// Contiguous mip payloads ordered mip 0 (`128x128`) .. mip 5 (`4x4`).
    pub mips: Vec<u8>,
}

impl EncodedBaseTile {
    pub fn expected_byte_len(bc1: bool) -> usize {
        if bc1 {
            BASE_TILE_BC1_BYTES
        } else {
            BASE_TILE_RGBA8_BYTES
        }
    }
}

/// Texel width/height of `mip` (`0..BASE_TILE_MIP_LEVELS`) for one base tile.
#[inline]
pub const fn base_tile_mip_side(mip: u32) -> u32 {
    BASE_TILE_SIDE >> mip
}

/// `(byte_offset, byte_len)` of `mip` (`0..BASE_TILE_MIP_LEVELS`) inside an
/// [`EncodedBaseTile::mips`] buffer.
pub const fn base_tile_mip_byte_range(mip: u32, bc1: bool) -> (usize, usize) {
    let mut offset = 0usize;
    let mut level = 0u32;
    while level < mip {
        let side = base_tile_mip_side(level) as usize;
        offset += if bc1 {
            (side / 4) * (side / 4) * 8
        } else {
            side * side * 4
        };
        level += 1;
    }
    let side = base_tile_mip_side(mip) as usize;
    let len = if bc1 {
        (side / 4) * (side / 4) * 8
    } else {
        side * side * 4
    };
    (offset, len)
}

/// Rounds a square side up to something a block-compressed format can encode.
pub fn block_aligned_side(side: u32) -> u32 {
    side.div_ceil(TEXTURE_BLOCK_SIDE) * TEXTURE_BLOCK_SIDE
}

/// Rounds a coordinate *down* to a block boundary.
///
/// Paired with [`block_aligned_side`] this grows the content rectangle
/// outward from the image on both axes, so block alignment can only ever
/// pull in padding and never crop an image pixel.
fn block_aligned_down(coordinate: u32) -> u32 {
    coordinate / TEXTURE_BLOCK_SIDE * TEXTURE_BLOCK_SIDE
}

/// Pixel format a billboard surface is uploaded in.
///
/// BC7 is what the GPU samples natively at 1 byte per texel instead of 4;
/// `Rgba8` is the fallback for an adapter without `TEXTURE_COMPRESSION_BC`,
/// and the format video frames always use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BillboardTextureFormat {
    #[default]
    Rgba8,
    Bc7,
}

/// What the negotiated render device will accept for billboard textures,
/// decided once at startup.
#[derive(Resource, Debug, Clone, Copy)]
pub struct BillboardTextureEncoding {
    pub format: BillboardTextureFormat,
    /// The device's `max_texture_dimension_2d`.
    ///
    /// A billboard's texture is one contiguous surface, so an image is
    /// decoded at source resolution up to this and scaled down past it.
    /// Exceeding it is not a soft failure — wgpu rejects the texture — and
    /// the catalog's largest side is 11656 px against a typical desktop
    /// limit of 16384, so the clamp is a guard rather than a routine path.
    pub max_texture_side: u32,
}

/// The lowest `max_texture_dimension_2d` any wgpu backend guarantees.
///
/// Used only when no render device is available (headless tests), where
/// assuming a desktop-class limit would let a test pass against a texture
/// no real adapter had agreed to.
const FALLBACK_MAX_TEXTURE_SIDE: u32 = 2048;

impl Default for BillboardTextureEncoding {
    fn default() -> Self {
        Self {
            format: BillboardTextureFormat::default(),
            max_texture_side: FALLBACK_MAX_TEXTURE_SIDE,
        }
    }
}

/// Number of mip levels in a full mip chain for a `width` x `height` texture
/// (from mip 0 down to 1x1, matching `wgpu::Extent3d::max_mips`).
#[inline]
pub const fn hero_mip_level_count(width: u32, height: u32) -> u32 {
    let max_side = if width > height { width } else { height };
    if max_side <= 1 {
        1
    } else {
        u32::BITS - max_side.leading_zeros()
    }
}

impl BillboardTextureFormat {
    pub fn wgpu_format(self) -> TextureFormat {
        match self {
            // Both are the sRGB variants: billboard pixels are sRGB-encoded,
            // and a linear format here would show as washed-out images.
            Self::Rgba8 => TextureFormat::Rgba8UnormSrgb,
            Self::Bc7 => TextureFormat::Bc7RgbaUnormSrgb,
        }
    }

    /// Bytes a single `width` x `height` mip level occupies in this format
    /// (block-padded to 4x4 texels for BC7, matching wgpu subresource upload
    /// layout).
    #[inline]
    pub const fn mip_level_bytes(self, width: u32, height: u32) -> usize {
        match self {
            Self::Rgba8 => width as usize * height as usize * 4,
            // 16 bytes per 4x4 block (sub-block tail mips like 2x2 and 1x1
            // occupy one full 16-byte block).
            Self::Bc7 => {
                let blocks_x = width.div_ceil(TEXTURE_BLOCK_SIDE) as usize;
                let blocks_y = height.div_ceil(TEXTURE_BLOCK_SIDE) as usize;
                blocks_x * blocks_y * 16
            }
        }
    }

    /// Total bytes a `width` x `height` full mip-chained surface occupies in
    /// this format (mip 0 down to 1x1).
    pub const fn surface_bytes(self, width: u32, height: u32) -> usize {
        if width == 0 || height == 0 {
            return 0;
        }
        let levels = hero_mip_level_count(width, height);
        let mut total = 0usize;
        let mut mip = 0u32;
        while mip < levels {
            let shifted_w = width >> mip;
            let shifted_h = height >> mip;
            let mw = if shifted_w == 0 { 1 } else { shifted_w };
            let mh = if shifted_h == 0 { 1 } else { shifted_h };
            total += self.mip_level_bytes(mw, mh);
            mip += 1;
        }
        total
    }
}

/// One billboard's whole texture: the image rectangle, encoded, in a single
/// contiguous buffer.
///
/// This used to be a grid of independently uploaded tiles. Each tile was its
/// own mesh with its own model matrix, and a rasterizer only guarantees
/// watertight adjacency between triangles whose transformed vertices are
/// bit-identical along the shared edge. Two neighbouring tiles reach that
/// edge through different matrices, so they differ by an ULP or two once the
/// billboard's rotation and world position are applied — and with MSAA off a
/// pixel on the boundary is then claimed by both quads or by neither.
/// Neither shows the clear colour: a one-pixel dark seam, appearing only at
/// the distances and orientations where the error crosses a pixel centre.
///
/// A single surface has no interior edge, so the seam cannot exist.
#[derive(Debug)]
pub struct BillboardSurface {
    /// Placement on the square, in its texel coordinates.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Number of mip levels packed contiguously in `pixels` (mip 0..N).
    pub mip_level_count: u32,
    /// Encoded texels in `format` — not necessarily RGBA bytes.
    pub pixels: Vec<u8>,
    pub format: BillboardTextureFormat,
}

/// Whether a surface's alpha channel has to survive its encoding.
///
/// The surface is cropped to the image rectangle, so the padding
/// `fit_rgba_to_square` adds is never part of it. What remains is decided
/// entirely by the source image: only one that carries its own transparency
/// reaches [`SurfaceAlpha::Mixed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceAlpha {
    /// Every texel is fully opaque.
    Opaque,
    /// Some texel is not, so alpha has to survive the encoding.
    Mixed,
}

/// Classifies a surface by a single pass over its alpha bytes.
///
/// Measured at ~0.3% of the surface's encode cost, and it decides which BC7
/// preset applies. Assuming opaque because the crop excludes the padding
/// would be cheaper still, but would silently erase the transparency of any
/// source image that carries its own — 6.8% of this catalog's PNGs.
fn classify_surface_alpha(rgba: &[u8]) -> SurfaceAlpha {
    if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255) {
        SurfaceAlpha::Opaque
    } else {
        SurfaceAlpha::Mixed
    }
}

#[derive(Debug)]
pub struct DecodedBillboardImage {
    /// Side of the square the image was fitted to. The surface's placement
    /// is expressed in this square's texel coordinates, so the quad can be
    /// sized against the billboard mesh without knowing the source aspect.
    pub side: u32,
    /// `None` only for a degenerate decode with no image pixels at all.
    pub surface: Option<BillboardSurface>,
    pub encode_tally: SurfaceEncodeTally,
    /// Displayed size of the video still or poster on this surface.
    pub video_source_size: Option<UVec2>,
}

/// Per-image record of how alpha classification decided to encode a surface.
///
/// The point of the classification is that an opaque surface encodes ~5x
/// faster. That does not show up in a throughput number when some later
/// stage is the binding constraint, so the split is measured directly here
/// and carried into the benchmark report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfaceEncodeTally {
    /// Surfaces with no transparency at all: the fast opaque preset.
    pub opaque_surfaces: usize,
    /// Surfaces carrying the source image's own transparency: the
    /// alpha-aware preset.
    pub mixed_surfaces: usize,
    pub opaque_texels: u64,
    pub mixed_texels: u64,
    pub opaque_encode_nanos: u64,
    pub mixed_encode_nanos: u64,
}

impl SurfaceEncodeTally {
    pub fn add(&mut self, other: &Self) {
        self.opaque_surfaces += other.opaque_surfaces;
        self.mixed_surfaces += other.mixed_surfaces;
        self.opaque_texels += other.opaque_texels;
        self.mixed_texels += other.mixed_texels;
        self.opaque_encode_nanos += other.opaque_encode_nanos;
        self.mixed_encode_nanos += other.mixed_encode_nanos;
    }
}

/// The constant rate a video's frames are resampled to for playback. Frame
/// indices count frames at `fps`, not the source's own frames, so a
/// variable-rate source still maps every playback time to one stable index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoTiming {
    fps: f32,
    /// The file's own rate, when known; capped playback shows the source
    /// frame nearest each playback frame.
    source_fps: Option<f32>,
}

impl VideoTiming {
    /// Plays at the native rate, capped at `max_fps`. An unknown native rate
    /// plays at the cap: ffmpeg resamples to whatever rate it is given, so
    /// the timing stays correct and only duplicate frames are wasted.
    pub fn new(native_fps: Option<f32>, max_fps: f32) -> Self {
        Self {
            fps: native_fps.map_or(max_fps, |native| native.min(max_fps)),
            source_fps: native_fps,
        }
    }

    pub fn fps(&self) -> f32 {
        self.fps
    }

    pub fn frame_index(&self, time_seconds: f32) -> u64 {
        (time_seconds.max(0.0) * self.fps).floor() as u64
    }

    pub fn frame_seconds(&self, frame_index: u64) -> f32 {
        frame_index as f32 / self.fps
    }

    /// A time an accurate seek lands on the source frame shown as
    /// `frame_index` from: half a source frame before it, since the seek
    /// keeps the first frame at or after the time, and the source frame
    /// shown can sit up to half a source frame before the playback frame.
    pub fn frame_seek_seconds(&self, frame_index: u64) -> f32 {
        let source_fps = self.source_fps.unwrap_or(self.fps);
        (self.frame_seconds(frame_index) - 0.5 / source_fps).max(0.0)
    }
}

/// Maximum encoded image file size accepted by [`open_image_file`] (256 MiB).
pub const MAX_IMAGE_FILE_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(unix)]
const fn unix_open_flags() -> i32 {
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64",
        )
    ))]
    const FLAGS: i32 = 0o100_000 | 0o4_000; // O_NOFOLLOW | O_NONBLOCK

    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "mips", target_arch = "mips64")
    ))]
    const FLAGS: i32 = 0o400_000 | 0o200; // O_NOFOLLOW | O_NONBLOCK

    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    const FLAGS: i32 = 0x20000 | 0x4000; // O_NOFOLLOW | O_NONBLOCK

    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64",
        ))
    ))]
    const FLAGS: i32 = 0o400_000 | 0o4_000; // O_NOFOLLOW | O_NONBLOCK

    #[cfg(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))]
    const FLAGS: i32 = 0x0100 | 0x0004; // O_NOFOLLOW | O_NONBLOCK

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    )))]
    compile_error!(
        "unsupported Unix target for unix_open_flags; add explicit O_NOFOLLOW | O_NONBLOCK constants"
    );

    FLAGS
}

#[cfg(unix)]
pub(crate) fn open_regular_image_file(path: &Path) -> Result<(File, std::fs::Metadata)> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(unix_open_flags())
        .open(path)
        .with_context(|| format!("failed to open image {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect opened image {}", path.display()))?;
    if !metadata.is_file() {
        bail!("refusing to open non-regular image file {}", path.display());
    }
    Ok((file, metadata))
}

#[cfg(any(windows, test))]
fn is_windows_device_path_str(raw: &str) -> bool {
    let norm = raw.replace('/', "\\").to_ascii_lowercase();
    if norm.starts_with(r"\\.\")
        || norm.starts_with(r"\\?\pipe\")
        || norm.starts_with(r"\\?\global\")
        || norm.starts_with(r"\\?\globalroot\")
    {
        return true;
    }
    for segment in norm.split('\\') {
        if segment.is_empty()
            || segment == "?"
            || (segment.len() == 2
                && segment.as_bytes()[0].is_ascii_alphabetic()
                && segment.as_bytes()[1] == b':')
        {
            continue;
        }
        let stem = segment.split(':').next().unwrap_or(segment);
        let stem = stem.split('.').next().unwrap_or(stem);
        let stem = stem.trim_end_matches([' ', '.']);
        if matches!(
            stem,
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "conin$"
                | "conout$"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        ) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn is_windows_device_path(path: &Path) -> bool {
    is_windows_device_path_str(&path.to_string_lossy())
}

#[cfg(windows)]
pub(crate) fn open_regular_image_file(path: &Path) -> Result<(File, std::fs::Metadata)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    if is_windows_device_path(path) {
        bail!("refusing to open device path {}", path.display());
    }
    let pre_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect image {}", path.display()))?;
    if pre_meta.file_type().is_symlink()
        || (pre_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || !pre_meta.is_file()
    {
        bail!("refusing to open non-regular image file {}", path.display());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .with_context(|| format!("failed to open image {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect opened image {}", path.display()))?;
    if metadata.file_type().is_symlink()
        || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || !metadata.is_file()
    {
        bail!("refusing to open non-regular image file {}", path.display());
    }
    Ok((file, metadata))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn open_regular_image_file(path: &Path) -> Result<(File, std::fs::Metadata)> {
    let pre_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect image {}", path.display()))?;
    if pre_meta.file_type().is_symlink() || !pre_meta.is_file() {
        bail!("refusing to open non-regular image file {}", path.display());
    }
    let file =
        File::open(path).with_context(|| format!("failed to open image {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect opened image {}", path.display()))?;
    if !metadata.is_file() {
        bail!("refusing to open non-regular image file {}", path.display());
    }
    Ok((file, metadata))
}

/// Decodes an image file preserving its native pixel layout (`Rgb8` for JPEGs
/// and opaque PNGs, `Rgba8` for images with alpha) so callers can avoid an
/// unnecessary 48-168 MiB `to_rgba8()` allocation and `munmap` TLB shootdown.
///
/// An animated image gives its first frame, laid out on the image's canvas.
///
/// Opens the path without following symlinks or blocking on special files
/// (`O_NOFOLLOW | O_NONBLOCK` on Unix, reparse-point/device guards on Windows)
/// and enforces [`MAX_IMAGE_FILE_BYTES`] before and during the read.
pub fn open_image_dynamic(path: &Path) -> Result<DynamicImage> {
    let (file, metadata) = open_regular_image_file(path)?;
    let declared_len = metadata.len();
    if declared_len == 0 {
        bail!("image file {} is empty", path.display());
    }
    if declared_len > MAX_IMAGE_FILE_BYTES {
        bail!(
            "image file {} exceeds {} byte limit ({declared_len} bytes)",
            path.display(),
            MAX_IMAGE_FILE_BYTES
        );
    }
    let mut bytes = Vec::with_capacity(declared_len.min(16 * 1024 * 1024) as usize);
    file.take(MAX_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read image {}", path.display()))?;
    if bytes.is_empty() {
        bail!("image file {} is empty", path.display());
    }
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        bail!(
            "image file {} exceeded {} byte limit while reading",
            path.display(),
            MAX_IMAGE_FILE_BYTES
        );
    }
    let mut reader = ImageReader::new(Cursor::new(&bytes[..]))
        .with_guessed_format()
        .with_context(|| format!("failed to detect image format for {}", path.display()))?;
    if reader.format().is_none() {
        if let Ok(format) = ImageFormat::from_path(path) {
            reader.set_format(format);
        }
    }
    let image = match reader.format() {
        Some(ImageFormat::Gif) => gif_first_frame(&bytes).and_then(|_| reader.decode()),
        _ => reader.decode(),
    };
    image.with_context(|| format!("failed to decode image {}", path.display()))
}

/// Where the first frame of the GIF in `bytes` is on its canvas, read before
/// any pixel is. It may stick out, where the picture is cut off, but one that
/// is wholly outside or has no size is an error: nothing would show.
///
/// What it leaves of the canvas is transparent, not the background color the
/// file may name, which browsers ignore too.
pub(crate) fn gif_first_frame(bytes: &[u8]) -> Result<URect, ImageError> {
    let broken = |cause: Box<dyn std::error::Error + Send + Sync>| {
        ImageError::Decoding(DecodingError::new(ImageFormat::Gif.into(), cause))
    };
    let mut decoder = gif::Decoder::new(bytes).map_err(|error| broken(error.into()))?;
    let canvas = URect::new(0, 0, decoder.width().into(), decoder.height().into());
    let frame = decoder
        .next_frame_info()
        .map_err(|error| broken(error.into()))?
        .ok_or_else(|| broken("the GIF has no picture".into()))?;
    let corner = UVec2::new(frame.left.into(), frame.top.into());
    let size = UVec2::new(frame.width.into(), frame.height.into());
    let frame = URect::from_corners(corner, corner + size);
    if canvas.intersect(frame).is_empty() {
        return Err(broken("the GIF's first picture is off its canvas".into()));
    }
    Ok(frame)
}

/// Splits a decode into its two expensive halves so a caller can check for
/// cancellation between them. Reading and parsing the file dominates for
/// large sources; the resize dominates for large targets.
pub fn open_image_file(path: &Path) -> Result<RgbaImage> {
    Ok(open_image_dynamic(path)?.into_rgba8())
}

#[cfg(test)]
pub fn fit_image_to_square(source: RgbaImage, max_texture_side: u32) -> Result<DecodedImage> {
    fit_rgba_to_square(source, max_texture_side)
}

/// The still frame a video billboard shows while it has no playing frame:
/// the first frame at or after `time_seconds`, which an accurate input seek
/// lands on. Needs no frame rate. A time with no frame after it (at or past
/// the end) falls back to the video's first frame, so the billboard still
/// gets a picture.
pub fn decode_video_still(
    path: &Path,
    time_seconds: f32,
    max_texture_side: u32,
) -> Result<DecodedImage> {
    #[cfg(all(test, unix))]
    if let Some((program, timeout)) = VIDEO_STILL_OVERRIDE
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .map(|entry| (entry.program.clone(), entry.timeout))
    {
        return decode_video_still_with(&program, timeout, path, time_seconds, max_texture_side);
    }
    decode_video_still_with(
        OsStr::new("ffmpeg"),
        VIDEO_STILL_TIMEOUT,
        path,
        time_seconds,
        max_texture_side,
    )
}

/// Simultaneous posters and seek thumbnails share a probe. Keep the
/// per-file lock separate so a slow file never stalls an unrelated one.
fn poster_chroma(
    path: &Path,
    probe: impl FnOnce() -> Result<crate::video_frame::Chroma>,
) -> crate::video_frame::Chroma {
    use std::{collections::HashMap, sync::Mutex, time::SystemTime};
    type Entry = (
        (u64, SystemTime),
        Arc<Mutex<Option<crate::video_frame::Chroma>>>,
    );
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, Entry>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let file = std::fs::metadata(path).ok()?;
    let revision = (file.len(), file.modified().ok()?);
    let slot = {
        let mut cache = CACHE.lock().unwrap();
        let (previous, value) = cache
            .entry(path.to_owned())
            .or_insert_with(|| (revision, Arc::default()));
        if *previous != revision {
            *previous = revision;
            *value = Arc::default();
        }
        value.clone()
    };
    let mut cached = slot.lock().unwrap();
    // A successful probe with no rotation is worth caching too. Failed
    // probes may recover on the next request.
    if cached.is_none() {
        *cached = probe().ok();
    }
    cached.flatten()
}

fn decode_video_still_with(
    program: &OsStr,
    timeout: Duration,
    path: &Path,
    time_seconds: f32,
    max_texture_side: u32,
) -> Result<DecodedImage> {
    let side = video_decode_side(max_texture_side);
    let started = Instant::now();
    let chroma = poster_chroma(path, || {
        let (info, _, _) = crate::media_probe::probe_video_file(path, started + timeout)?;
        Ok(info.video.and_then(|v| v.chroma))
    });
    decode_video_still_attempts(
        path,
        time_seconds,
        timeout,
        started,
        |seek_seconds, deadline| {
            decode_rgba_video_frame(program, path, side, seek_seconds, deadline, &[], chroma)
        },
    )
}

fn decode_video_still_attempts(
    path: &Path,
    time_seconds: f32,
    timeout: Duration,
    started: Instant,
    mut decode_frame: impl FnMut(Option<f32>, Instant) -> Result<DecodedImage>,
) -> Result<DecodedImage> {
    let deadline = started + timeout;
    let timeout_context = || {
        format!(
            "ffmpeg timed out after {:.1}s decoding {}",
            timeout.as_secs_f64(),
            path.display()
        )
    };

    if time_seconds > 0.0 {
        match decode_frame(Some(time_seconds), deadline) {
            Ok(frame) => return Ok(frame),
            Err(error) if error.downcast_ref::<CommandTimedOut>().is_some() => {
                return Err(error.context(timeout_context()));
            }
            Err(error) => eprintln!(
                "No still at {time_seconds:.3}s in {}, showing the first frame: {error:#}",
                path.display()
            ),
        }
    }

    let frame = match decode_frame(None, deadline) {
        Ok(frame) => frame,
        Err(error) if error.downcast_ref::<CommandTimedOut>().is_some() => {
            return Err(error.context(timeout_context()));
        }
        Err(error) => return Err(error.context("failed to decode the first video frame")),
    };
    Ok(frame)
}

/// ffmpeg arguments that stream a video's frames from `start_frame_index` on
/// at their native dimensions, one frame per playback frame at `timing`'s
/// rate. The seek is an input seek, so ffmpeg jumps to the preceding keyframe
/// and decodes forward only from there; the first frame out is the start
/// frame.
///
/// Native planes pass through the graph on one thread. Give swscale
/// several rows at once when the decoder has to supply RGBA instead.
/// Subtitles are drawn by libass at the source resolution, before the frame
/// is scaled down, so they look as they do in a player (see
/// [`subtitle_filters`]).
pub fn video_stream_arguments(
    source: &VideoSource,
    timing: VideoTiming,
    start_frame_index: u64,
    native: Option<&crate::video_frame::Native>,
    chroma: crate::video_frame::Chroma,
) -> Vec<OsString> {
    let start_seconds = timing.frame_seconds(start_frame_index);
    let mut arguments: Vec<OsString> = [
        "-hwaccel".to_owned(),
        "auto".to_owned(),
        "-threads".to_owned(),
        "2".to_owned(),
        "-ss".to_owned(),
        format!("{start_seconds:.6}"),
    ]
    .map(OsString::from)
    .into();
    arguments.extend(source.location.input_arguments());
    let video_map = source
        .video_stream_index
        .map_or_else(|| "0:V:0".to_owned(), |index| format!("0:{index}"));
    arguments.extend(["-map".into(), video_map.into()]);
    // Resampling to the playback rate before anything else means frames the
    // playback rate drops are never drawn on or scaled.
    let threads = if native.is_none() {
        crate::video_frame::RGBA_THREADS
    } else {
        "1"
    };
    let mut filters = vec![format!("fps={}", timing.fps())];
    filters.extend(subtitle_filters(source, start_seconds));
    filters.push(crate::video_frame::output_filter(native, chroma));
    arguments.extend(
        [
            "-an".to_owned(),
            "-sn".to_owned(),
            "-dn".to_owned(),
            "-filter_threads".to_owned(),
            threads.to_owned(),
            "-vf".to_owned(),
            filters.join(","),
        ]
        .map(OsString::from),
    );
    arguments.extend(crate::video_frame::passthrough_args().map(OsString::from));
    arguments.extend(crate::video_frame::OUTPUT.map(OsString::from));
    arguments
}

/// ffmpeg arguments that write the frame at `time_seconds` to `output` as
/// an image at the source resolution, with the subtitles playback draws.
pub fn still_frame_arguments(
    source: &VideoSource,
    time_seconds: f32,
    output: &Path,
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> =
        vec!["-ss".into(), format!("{:.6}", time_seconds.max(0.0)).into()];
    arguments.extend(source.location.input_arguments());
    if let Some(stream_index) = source.video_stream_index {
        arguments.extend(["-map".into(), format!("0:{stream_index}").into()]);
    }
    let filters = subtitle_filters(source, time_seconds.max(0.0));
    if !filters.is_empty() {
        arguments.extend(["-vf".into(), filters.join(",").into()]);
    }
    arguments.extend(["-frames:v", "1", "-y"].map(OsString::from));
    arguments.push(output.as_os_str().to_owned());
    arguments
}

/// Filters drawing `source`'s subtitles onto frames whose timestamps start
/// at zero for playback time `start_seconds`, as an input seek leaves them:
/// the subtitles filter times its events by the file's own clock, which
/// starts at the file's first timestamp, so timestamps are shifted to that
/// clock (less the subtitle delay) around it.
fn subtitle_filters(source: &VideoSource, start_seconds: f32) -> Vec<String> {
    // The subtitles filter reads its track from a file; streams have none
    // to draw.
    let (Some(subtitles), MediaLocation::File(path)) = (source.subtitles, &source.location) else {
        return Vec::new();
    };
    let file_offset = start_seconds + subtitles.file_start_seconds - subtitles.delay_seconds;
    vec![
        format!("setpts=PTS{}/TB", signed_seconds(file_offset)),
        format!(
            "subtitles=filename={}:si={}",
            filter_graph_path(path),
            subtitles.track_kind_index
        ),
        format!("setpts=PTS{}/TB", signed_seconds(-file_offset)),
    ]
}

/// File and picture timestamps from the same probe, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct VideoStart {
    pub origin_us: i64,
    pub picture_us: i64,
}

impl VideoStart {
    pub fn origin(self) -> f64 {
        self.origin_us as f64 / 1_000_000.0
    }
}

/// What a decode reads: a file on disk, or a stream on the web with the
/// HTTP headers its server expects.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MediaLocation {
    File(PathBuf),
    /// A user-picked local video, never a playlist or a network input.
    SingleVideo(PathBuf, VideoStart),
    Web(Arc<MediaInput>),
}

impl MediaLocation {
    /// `input` as a location: a local path the server answered with is a
    /// file, anything else a web address.
    pub fn of_input(input: &MediaInput) -> Self {
        let is_web = ["http://", "https://"].iter().any(|scheme| {
            input
                .url
                .get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        });
        if is_web {
            Self::Web(Arc::new(input.clone()))
        } else {
            Self::File(PathBuf::from(&input.url))
        }
    }

    /// ffmpeg's and ffprobe's arguments for reading this: a web stream's
    /// options, then `-i` and the input.
    pub fn input_arguments(&self) -> Vec<OsString> {
        match self {
            Self::File(path) => vec!["-i".into(), path.as_os_str().to_owned()],
            Self::SingleVideo(path, _) => SINGLE_VIDEO_OPTIONS
                .iter()
                .map(OsString::from)
                .chain([OsString::from("-i"), path.as_os_str().to_owned()])
                .collect(),
            Self::Web(input) => {
                let mut arguments: Vec<OsString> = input
                    .ffmpeg_options()
                    .into_iter()
                    .chain(WEB_RECONNECT_OPTIONS.map(str::to_owned))
                    .map(OsString::from)
                    .collect();
                arguments.extend(["-i".into(), OsString::from(&input.url)]);
                arguments
            }
        }
    }
}

/// Which input, picture stream and subtitles a video decode reads.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoSource {
    pub location: MediaLocation,
    /// The picture stream to decode, as ffmpeg's `-map 0:<index>` takes;
    /// `None` leaves the choice to ffmpeg.
    pub video_stream_index: Option<usize>,
    pub subtitles: Option<SubtitleBurn>,
}

/// Subtitles drawn into a video's frames as it decodes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubtitleBurn {
    /// Position of the track among the file's subtitle tracks.
    pub track_kind_index: usize,
    /// Seconds the subtitles show later than the file times them.
    pub delay_seconds: f32,
    /// The file's first timestamp (see `MediaInfo::start_seconds`).
    pub file_start_seconds: f32,
}

/// `+1.500000` or `-1.500000`: an expression term that stays valid whatever
/// the sign.
fn signed_seconds(seconds: f32) -> String {
    let sign = if seconds < 0.0 { '-' } else { '+' };
    format!("{sign}{:.6}", seconds.abs())
}

/// `path` as a filter option value inside a filter graph. The option parser
/// and the graph parser each unescape once: the option level needs `\`, `'`
/// and `:` escaped, and the graph level takes the result single-quoted, where
/// only a quote itself has to step outside the quotes.
fn filter_graph_path(path: &Path) -> String {
    let mut option_escaped = String::new();
    for character in path.to_string_lossy().chars() {
        if matches!(character, '\\' | '\'' | ':') {
            option_escaped.push('\\');
        }
        option_escaped.push(character);
    }
    format!("'{}'", option_escaped.replace('\'', r"'\''"))
}

/// Has ffmpeg ask for the rest when a web host breaks off or goes silent.
/// It pauses for longer each time and gives up at a pause of over 5 seconds.
const WEB_RECONNECT_OPTIONS: [&str; 4] = ["-reconnect", "1", "-reconnect_delay_max", "5"];

// Autodetection must not interpret a chosen movie as a manifest that
// names other files. Use the same input restrictions on every open.
const SINGLE_VIDEO_OPTIONS: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,ogg,mpegts,mpeg,flv,asf",
];

pub(crate) fn single_video_preview(
    path: &Path,
    side: u32,
    chroma: crate::video_frame::Chroma,
) -> Result<DecodedImage> {
    let side = video_decode_side(side);
    let frame = decode_rgba_video_frame(
        OsStr::new("ffmpeg"),
        path,
        side,
        None,
        Instant::now() + VIDEO_STILL_TIMEOUT,
        &SINGLE_VIDEO_OPTIONS,
        chroma,
    )?;
    Ok(frame)
}

/// PAM carries the post-rotation dimensions in a short header. Unlike a raw
/// square it preserves even fully transparent rows, including on a seek.
fn decode_rgba_video_frame(
    program: &OsStr,
    path: &Path,
    side: u32,
    input_seek_seconds: Option<f32>,
    deadline: Instant,
    input_options: &[&str],
    chroma: crate::video_frame::Chroma,
) -> Result<DecodedImage> {
    let mut command = Command::new(program);
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if let Some(seconds) = input_seek_seconds {
        command.args(["-ss".to_owned(), format!("{seconds:.6}")]);
    }
    command
        .args(input_options)
        .arg("-i")
        .arg(path)
        .args(["-map", "0:V:0", "-frames:v", "1", "-c:v", "pam"])
        .args([
            "-filter_threads",
            crate::video_frame::RGBA_THREADS,
            "-vf",
            &crate::video_frame::poster_filter(chroma),
        ])
        .args(["-sws_flags", crate::video_frame::CHROMA_FILTER])
        .args(["-an", "-f", "image2pipe", "-pix_fmt", "rgba", "pipe:1"]);

    let output = run_command_bounded(command, crate::video_frame::MAX_RGBA_BYTES + 256, deadline)
        .map_err(|error| {
        if error.downcast_ref::<CommandTimedOut>().is_some() {
            error
        } else {
            error.context(format!(
                "failed to run {} for {}",
                program.to_string_lossy(),
                path.display()
            ))
        }
    })?;
    if !output.status.success() {
        bail!("ffmpeg failed for {}: {}", path.display(), output.stderr);
    }
    let mut bytes = output.stdout;
    let parse = || -> Option<(usize, UVec2)> {
        let end = bytes[..bytes.len().min(256)]
            .windows(7)
            .position(|w| w == b"ENDHDR\n")?
            + 7;
        let header = std::str::from_utf8(&bytes[..end]).ok()?;
        let value = |name| {
            header
                .lines()
                .find_map(|line| line.strip_prefix(name))?
                .parse::<u32>()
                .ok()
        };
        let size = UVec2::new(value("WIDTH ")?, value("HEIGHT ")?);
        (header.starts_with("P7\n")
            && value("DEPTH ") == Some(4)
            && value("MAXVAL ") == Some(255)
            && crate::video_frame::rgba_bytes(size)? == bytes.len() - end)
            .then_some((end, size))
    };
    let (start, size) =
        parse().with_context(|| format!("ffmpeg returned no frame for {}", path.display()))?;
    bytes.copy_within(start.., 0);
    bytes.truncate(bytes.len() - start);
    Ok(DecodedImage::video(size, bytes, side))
}

pub fn billboard_surface_to_bevy_image(surface: BillboardSurface) -> Image {
    billboard_surface_image(
        surface.width,
        surface.height,
        surface.mip_level_count,
        surface.pixels,
        surface.format,
    )
}

/// Builds a Bevy [`Image`] for one billboard surface.
///
/// Deliberately does *not* go through [`Image::new`]: that constructor
/// asserts `size.volume() * format.pixel_size() == data.len()`, and
/// `pixel_size()` panics outright for block-compressed formats ("Using
/// pixel_size for compressed textures is invalid"). Since the assert is a
/// `debug_assert`, routing BC7 through it would panic in every debug build
/// while release builds happened to work — the worst possible failure mode.
/// Trilinear clamped sampler with 16x anisotropic filtering shared by billboard
/// and interactive world-UI surfaces so oblique views stay sharp without shimmer.
pub(crate) fn billboard_trilinear_sampler() -> ImageSampler {
    ImageSampler::Descriptor(ImageSamplerDescriptor {
        address_mode_u: ImageAddressMode::ClampToEdge,
        address_mode_v: ImageAddressMode::ClampToEdge,
        address_mode_w: ImageAddressMode::ClampToEdge,
        mag_filter: ImageFilterMode::Linear,
        min_filter: ImageFilterMode::Linear,
        mipmap_filter: ImageFilterMode::Linear,
        anisotropy_clamp: 16,
        ..Default::default()
    })
}

fn billboard_surface_image(
    width: u32,
    height: u32,
    mip_level_count: u32,
    data: Vec<u8>,
    format: BillboardTextureFormat,
) -> Image {
    let mip_level_count = mip_level_count.clamp(1, hero_mip_level_count(width, height));
    let mut image = Image {
        data: Some(data),
        ..Default::default()
    };
    image.texture_descriptor.dimension = TextureDimension::D2;
    image.texture_descriptor.size = Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    image.texture_descriptor.mip_level_count = mip_level_count;
    image.texture_descriptor.format = format.wgpu_format();
    image.sampler = billboard_trilinear_sampler();
    image.asset_usage = RenderAssetUsages::RENDER_WORLD;
    image
}

/// Bytes a `source` image will occupy once fitted to a block-aligned square
/// and encoded, covering only the image rectangle.
///
/// The VRAM budget is charged before a decode starts, so this has to model
/// the same cropping [`encode_billboard_surface`] performs. Charging the
/// whole square would over-charge every non-square image by the padding it
/// never allocates.
pub fn billboard_surface_bytes(source: UVec2, format: BillboardTextureFormat) -> usize {
    let side = block_aligned_side(source.x.max(source.y));
    let width = source.x.min(side);
    let height = source.y.min(side);
    if width == 0 || height == 0 {
        return 0;
    }
    // The image is centred and block-snapped, matching `fit_rgba_to_square`.
    let offset_x = block_aligned_down((side - width) / 2);
    let offset_y = block_aligned_down((side - height) / 2);
    let surface_width = block_aligned_side(offset_x + width).min(side) - offset_x;
    let surface_height = block_aligned_side(offset_y + height).min(side) - offset_y;
    format.surface_bytes(surface_width, surface_height)
}

/// Encodes a decoded square's image rectangle into one contiguous surface.
///
/// This runs on the decode worker, keeping the large pixel copies and the
/// BC7 encode off the render thread.
///
/// The surface covers the *content* rectangle, not the square. Everything
/// outside it is padding `fit_rgba_to_square` added to make a non-square
/// source square; including any of it would put transparency in the surface
/// and force the alpha-aware BC7 preset, which measures 5.2x slower, to
/// shade fragments the alpha mask then throws away. Only 1.1% of a sampled
/// catalog is square, so the crop is what keeps nearly every encode on the
/// fast path.
pub fn encode_billboard_surface(
    decoded: &DecodedImage,
    format: BillboardTextureFormat,
) -> DecodedBillboardImage {
    let format = if decoded.video_size.is_some() {
        BillboardTextureFormat::Rgba8
    } else {
        format
    };
    let mut side = decoded.side;
    let content = decoded.content;
    let mut encode_tally = SurfaceEncodeTally::default();
    if content.is_empty() {
        return DecodedBillboardImage {
            side,
            surface: None,
            encode_tally,
            video_source_size: None,
        };
    }

    let mut x = content.min.x;
    let mut y = content.min.y;
    let mut width = content.width();
    let mut height = content.height();

    let source_stride = decoded.stride();
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for row in y..(y + height) {
        let start = row as usize * source_stride + x as usize * 4;
        rgba.extend_from_slice(&decoded.rgba[start..(start + width as usize * 4)]);
    }

    // BC7 textures must have 4x4-aligned mip-0 dimensions for wgpu/Vulkan. Still
    // image decodes already block-snap in `fit_rgba_to_square`. Normalize
    // other square inputs in linear light before BC7 encoding.
    if format == BillboardTextureFormat::Bc7
        && (!width.is_multiple_of(TEXTURE_BLOCK_SIDE) || !height.is_multiple_of(TEXTURE_BLOCK_SIDE))
    {
        let aligned_w = block_aligned_side(width);
        let aligned_h = block_aligned_side(height);
        rgba = resize_rgba_linear(&rgba, width, height, aligned_w, aligned_h);
        if x == 0 && y == 0 && width == side && height == side {
            side = aligned_w.max(aligned_h);
        } else {
            x = block_aligned_down(x);
            y = block_aligned_down(y);
            side = block_aligned_side(side)
                .max(x + aligned_w)
                .max(y + aligned_h);
        }
        width = aligned_w;
        height = aligned_h;
    }
    if format == BillboardTextureFormat::Bc7 {
        debug_assert_eq!(
            (x % TEXTURE_BLOCK_SIDE, y % TEXTURE_BLOCK_SIDE),
            (0, 0),
            "BC7 content origin must be block-aligned"
        );
        debug_assert_eq!(
            (width % TEXTURE_BLOCK_SIDE, height % TEXTURE_BLOCK_SIDE),
            (0, 0),
            "BC7 content extent must be block-aligned"
        );
    }

    if decoded.video_size.is_some() {
        x = (side - width) / 2;
        y = (side - height) / 2;
    }
    let alpha = classify_surface_alpha(&rgba);
    let texels = u64::from(width) * u64::from(height);
    let encode_start = Instant::now();
    let (pixels, mip_level_count) = if decoded.video_size.is_some() {
        video_mips(rgba, UVec2::new(width, height))
    } else {
        encode_rgba_mip_chain(rgba, width, height, format, alpha)
    };
    let encode_nanos = encode_start.elapsed().as_nanos() as u64;
    match alpha {
        SurfaceAlpha::Opaque => {
            encode_tally.opaque_surfaces += 1;
            encode_tally.opaque_texels += texels;
            encode_tally.opaque_encode_nanos += encode_nanos;
        }
        SurfaceAlpha::Mixed => {
            encode_tally.mixed_surfaces += 1;
            encode_tally.mixed_texels += texels;
            encode_tally.mixed_encode_nanos += encode_nanos;
        }
    }

    DecodedBillboardImage {
        side,
        surface: Some(BillboardSurface {
            x,
            y,
            width,
            height,
            mip_level_count,
            pixels,
            format,
        }),
        encode_tally,
        video_source_size: None,
    }
}

/// Compresses one RGBA mip level to BC7 and appends it into `out`.
///
/// When `width` or `height` is not a multiple of 4 (lower mip levels such as
/// 66x98, 33x49, 2x2, 1x1), right and bottom edges are replicated into
/// `pad_scratch` up to the next 4x4 block boundary as required by wgpu/Vulkan.
///
/// The `ultra_fast` presets measured ~48 dB PSNR (mean error under 1/255) on
/// a sample of this catalog — below what the eye resolves — while the slower
/// presets cost 3x to 12x more for error that is already invisible.
///
/// An opaque surface encodes **5.15x faster** at very slightly *better*
/// quality, since the opaque modes spend their whole bit budget on colour
/// instead of reserving some for a channel that never varies.
fn compress_rgba_mip_to_bc7_into(
    rgba: &[u8],
    width: u32,
    height: u32,
    alpha: SurfaceAlpha,
    pad_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let settings = match alpha {
        SurfaceAlpha::Opaque => bc7::opaque_ultra_fast_settings(),
        SurfaceAlpha::Mixed => bc7::alpha_ultra_fast_settings(),
    };
    let mip_bytes = BillboardTextureFormat::Bc7.mip_level_bytes(width, height);
    let out_start = out.len();
    out.resize(out_start + mip_bytes, 0);

    if width.is_multiple_of(TEXTURE_BLOCK_SIDE) && height.is_multiple_of(TEXTURE_BLOCK_SIDE) {
        let surface = RgbaSurface {
            width,
            height,
            stride: width * 4,
            data: rgba,
        };
        bc7::compress_blocks_into(
            &settings,
            &surface,
            &mut out[out_start..out_start + mip_bytes],
        );
        return;
    }

    let aligned_w = block_aligned_side(width);
    let aligned_h = block_aligned_side(height);
    let src_row_bytes = width as usize * 4;
    let dst_row_bytes = aligned_w as usize * 4;
    let padded_len = dst_row_bytes * aligned_h as usize;
    pad_scratch.resize(padded_len, 0);
    for y in 0..height as usize {
        let src_start = y * src_row_bytes;
        let dst_start = y * dst_row_bytes;
        pad_scratch[dst_start..dst_start + src_row_bytes]
            .copy_from_slice(&rgba[src_start..src_start + src_row_bytes]);
        if aligned_w > width {
            let last_px = [
                rgba[src_start + src_row_bytes - 4],
                rgba[src_start + src_row_bytes - 3],
                rgba[src_start + src_row_bytes - 2],
                rgba[src_start + src_row_bytes - 1],
            ];
            for x in width as usize..aligned_w as usize {
                let p = dst_start + x * 4;
                pad_scratch[p..p + 4].copy_from_slice(&last_px);
            }
        }
    }
    if aligned_h > height {
        let last_row_start = (height as usize - 1) * dst_row_bytes;
        for y in height as usize..aligned_h as usize {
            let dst_start = y * dst_row_bytes;
            pad_scratch.copy_within(last_row_start..last_row_start + dst_row_bytes, dst_start);
        }
    }

    let surface = RgbaSurface {
        width: aligned_w,
        height: aligned_h,
        stride: aligned_w * 4,
        data: &pad_scratch[..padded_len],
    };
    bc7::compress_blocks_into(
        &settings,
        &surface,
        &mut out[out_start..out_start + mip_bytes],
    );
}

/// Encodes a full linear-light mip chain (mip 0 down to 1x1) from an RGBA8
/// mip-0 buffer into contiguous `LayerMajor` bytes for `format`.
/// Unpadded opaque intermediate mip captured during Hero mip-chain generation
/// for fast post-Hero Tier-1 Mid encoding without retaining the full-resolution
/// `DynamicImage` in RAM across Hero/Mid encoding.
pub enum CapturedHeroMip {
    Rgb8 {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        source_size: UVec2,
    },
    Rgba8 {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        source_size: UVec2,
    },
}

/// Optional coarsest-unpadded mip capture requests evaluated during Hero
/// mip-chain generation (always decided against unpadded content dimensions).
struct HeroMipCaptureSpec {
    mid_min_w: u32,
    mid_min_h: u32,
    want_mid: bool,
    base_min_w: u32,
    base_min_h: u32,
    want_base: bool,
}

#[derive(Default)]
struct HeroMipCaptures {
    mid: Option<(Vec<u8>, u32, u32)>,
    base: Option<(Vec<u8>, u32, u32)>,
}

fn encode_rgba_mip_chain(
    current: Vec<u8>,
    width: u32,
    height: u32,
    format: BillboardTextureFormat,
    alpha: SurfaceAlpha,
) -> (Vec<u8>, u32) {
    let (out, levels, _) =
        encode_rgba_mip_chain_capturing(current, width, height, format, alpha, None);
    (out, levels)
}

fn encode_rgba_mip_chain_capturing(
    mut current: Vec<u8>,
    width: u32,
    height: u32,
    format: BillboardTextureFormat,
    alpha: SurfaceAlpha,
    capture_spec: Option<&HeroMipCaptureSpec>,
) -> (Vec<u8>, u32, HeroMipCaptures) {
    let levels = hero_mip_level_count(width, height);
    let total_bytes = format.surface_bytes(width, height);
    if format == BillboardTextureFormat::Rgba8 {
        // Take ownership of mip 0 directly and generate subsequent mips into
        // the same contiguous buffer so mip 0 is never duplicated in memory.
        let mut out = current;
        let mut prev_start = 0usize;
        let mut prev_end = (width as usize) * (height as usize) * 4;
        debug_assert_eq!(out.len(), prev_end);
        out.resize(total_bytes, 0);
        let mut mw = width;
        let mut mh = height;
        let mut captures = HeroMipCaptures::default();
        for mip in 1..levels {
            let next_w = (mw >> 1).max(1);
            let next_h = (mh >> 1).max(1);
            let next_bytes = (next_w as usize) * (next_h as usize) * 4;
            let (written, rest) = out.split_at_mut(prev_end);
            let dst = &mut rest[..next_bytes];
            downsample_rgba8_linear_antiring_into(
                &written[prev_start..prev_end],
                mw,
                mh,
                next_w,
                next_h,
                dst,
            );
            if let Some(spec) = capture_spec {
                let has_next = mip + 1 < levels;
                if spec.want_mid
                    && captures.mid.is_none()
                    && next_w >= spec.mid_min_w
                    && next_h >= spec.mid_min_h
                    && (!has_next
                        || (next_w >> 1).max(1) < spec.mid_min_w
                        || (next_h >> 1).max(1) < spec.mid_min_h)
                {
                    captures.mid = Some((dst.to_vec(), next_w, next_h));
                }
                if spec.want_base
                    && captures.base.is_none()
                    && next_w >= spec.base_min_w
                    && next_h >= spec.base_min_h
                    && (!has_next
                        || (next_w >> 1).max(1) < spec.base_min_w
                        || (next_h >> 1).max(1) < spec.base_min_h)
                {
                    captures.base = Some((dst.to_vec(), next_w, next_h));
                }
            }
            prev_start = prev_end;
            prev_end += next_bytes;
            mw = next_w;
            mh = next_h;
        }
        debug_assert_eq!(prev_end, total_bytes);
        return (out, levels, captures);
    }
    let mut out = Vec::with_capacity(total_bytes);
    let mut pad_scratch = Vec::new();
    let mut mw = width;
    let mut mh = height;
    let mut captures = HeroMipCaptures::default();

    for mip in 0..levels {
        if let Some(spec) = capture_spec {
            if mip >= 1 {
                let next_w = (mw >> 1).max(1);
                let next_h = (mh >> 1).max(1);
                let has_next = mip + 1 < levels;
                if spec.want_mid
                    && captures.mid.is_none()
                    && mw >= spec.mid_min_w
                    && mh >= spec.mid_min_h
                    && (!has_next || next_w < spec.mid_min_w || next_h < spec.mid_min_h)
                {
                    captures.mid = Some((current.clone(), mw, mh));
                }
                if spec.want_base
                    && captures.base.is_none()
                    && mw >= spec.base_min_w
                    && mh >= spec.base_min_h
                    && (!has_next || next_w < spec.base_min_w || next_h < spec.base_min_h)
                {
                    captures.base = Some((current.clone(), mw, mh));
                }
            }
        }
        debug_assert_eq!(format, BillboardTextureFormat::Bc7);
        compress_rgba_mip_to_bc7_into(&current, mw, mh, alpha, &mut pad_scratch, &mut out);
        if mip + 1 < levels {
            let next_w = (mw >> 1).max(1);
            let next_h = (mh >> 1).max(1);
            current = resize_rgba_linear(&current, mw, mh, next_w, next_h);
            mw = next_w;
            mh = next_h;
        }
    }
    debug_assert_eq!(out.len(), total_bytes);
    (out, levels, captures)
}

/// Compresses a block-aligned opaque RGB8 buffer straight into BC7 in
/// L2-cache-friendly 64-row horizontal strips without allocating a full-frame
/// RGBA8 copy (eliminating 48-168 MiB `mmap`/`munmap` churn on high-res JPEGs).
fn compress_rgb_surface_to_bc7_striped_into(
    src_rgb: &[u8],
    src_width: u32,
    src_height: u32,
    aligned_width: u32,
    aligned_height: u32,
    strip_rgba: &mut Vec<u8>,
    out: &mut [u8],
) {
    const STRIP_ROWS: u32 = 64;
    let total_blocks = ((aligned_width / 4) as usize) * ((aligned_height / 4) as usize);
    debug_assert_eq!(out.len(), total_blocks * 16);
    let settings = bc7::opaque_ultra_fast_settings();
    let row_rgba_bytes = aligned_width as usize * 4;
    let needed_strip = row_rgba_bytes * (STRIP_ROWS.min(aligned_height) as usize);
    if strip_rgba.len() < needed_strip {
        strip_rgba.resize(needed_strip, 0);
    }
    let src_w = src_width as usize;
    let src_h = src_height as usize;
    let aligned_w = aligned_width as usize;
    let src_stride = src_w * 3;
    let blocks_per_row = (aligned_width / 4) as usize;

    let mut y = 0u32;
    while y < aligned_height {
        let rows = STRIP_ROWS.min(aligned_height - y);
        let strip_len = rows as usize * row_rgba_bytes;
        let strip_slice = &mut strip_rgba[..strip_len];
        for r in 0..rows as usize {
            let sy = ((y as usize) + r).min(src_h.saturating_sub(1));
            let src_row = &src_rgb[sy * src_stride..(sy + 1) * src_stride];
            let dst_row = &mut strip_slice[r * row_rgba_bytes..(r + 1) * row_rgba_bytes];
            for x in 0..src_w {
                let s = x * 3;
                let d = x * 4;
                dst_row[d] = src_row[s];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s + 2];
                dst_row[d + 3] = 255;
            }
            if aligned_w > src_w {
                let last_s = (src_w - 1) * 3;
                let last_px = [
                    src_row[last_s],
                    src_row[last_s + 1],
                    src_row[last_s + 2],
                    255,
                ];
                for x in src_w..aligned_w {
                    let d = x * 4;
                    dst_row[d..d + 4].copy_from_slice(&last_px);
                }
            }
        }
        let surface = RgbaSurface {
            width: aligned_width,
            height: rows,
            stride: aligned_width * 4,
            data: strip_slice,
        };
        let block_row_start = (y / 4) as usize * blocks_per_row * 16;
        let block_bytes = (rows / 4) as usize * blocks_per_row * 16;
        bc7::compress_blocks_into(
            &settings,
            &surface,
            &mut out[block_row_start..block_row_start + block_bytes],
        );
        y += rows;
    }
}

/// Encodes a full linear-light BC7 mip chain directly from an opaque RGB8
/// source (`src_width` x `src_height` edge-replicated to block-aligned
/// `aligned_width` x `aligned_height`), staying bit-identical to
/// [`encode_rgba_mip_chain`] while avoiding a full-frame RGBA8 copy.
fn encode_rgb_bc7_mip_chain_capturing(
    src_rgb: &[u8],
    src_width: u32,
    src_height: u32,
    aligned_width: u32,
    aligned_height: u32,
    capture_spec: Option<&HeroMipCaptureSpec>,
) -> (Vec<u8>, u32, HeroMipCaptures) {
    let levels = hero_mip_level_count(aligned_width, aligned_height);
    let total_bytes = BillboardTextureFormat::Bc7.surface_bytes(aligned_width, aligned_height);
    let mut out = vec![0u8; total_bytes];
    let mut strip_rgba = Vec::new();
    let mut captures = HeroMipCaptures::default();
    let mip0_bytes = BillboardTextureFormat::Bc7.mip_level_bytes(aligned_width, aligned_height);
    compress_rgb_surface_to_bc7_striped_into(
        src_rgb,
        src_width,
        src_height,
        aligned_width,
        aligned_height,
        &mut strip_rgba,
        &mut out[..mip0_bytes],
    );
    let mut offset = mip0_bytes;
    if levels > 1 {
        let mut mw = (aligned_width >> 1).max(1);
        let mut mh = (aligned_height >> 1).max(1);
        let mut current_rgb = downsample_mip_rgb_from_clamped(
            src_rgb,
            src_width,
            src_height,
            aligned_width,
            aligned_height,
            mw,
            mh,
        );
        for mip in 1..levels {
            if let Some(spec) = capture_spec {
                let next_w = (mw >> 1).max(1);
                let next_h = (mh >> 1).max(1);
                let has_next = mip + 1 < levels;
                if spec.want_mid
                    && captures.mid.is_none()
                    && mw >= spec.mid_min_w
                    && mh >= spec.mid_min_h
                    && (!has_next || next_w < spec.mid_min_w || next_h < spec.mid_min_h)
                {
                    captures.mid = Some((current_rgb.clone(), mw, mh));
                }
                if spec.want_base
                    && captures.base.is_none()
                    && mw >= spec.base_min_w
                    && mh >= spec.base_min_h
                    && (!has_next || next_w < spec.base_min_w || next_h < spec.base_min_h)
                {
                    captures.base = Some((current_rgb.clone(), mw, mh));
                }
            }
            let mip_bytes = BillboardTextureFormat::Bc7.mip_level_bytes(mw, mh);
            let pad_w = block_aligned_side(mw);
            let pad_h = block_aligned_side(mh);
            compress_rgb_surface_to_bc7_striped_into(
                &current_rgb,
                mw,
                mh,
                pad_w,
                pad_h,
                &mut strip_rgba,
                &mut out[offset..offset + mip_bytes],
            );
            offset += mip_bytes;
            if mip + 1 < levels {
                let next_w = (mw >> 1).max(1);
                let next_h = (mh >> 1).max(1);
                current_rgb = resize_rgb_linear(&current_rgb, mw, mh, next_w, next_h);
                mw = next_w;
                mh = next_h;
            }
        }
    }
    debug_assert_eq!(offset, total_bytes);
    (out, levels, captures)
}

/// Owned entry point that encodes a still Hero surface plus optional Base
/// piggyback and optional unpadded Hero-mip capture for post-Hero Mid encoding.
///
/// Eligibility for Hero-mip shortcuts is decided strictly against unpadded
/// content dimensions (`width == target_width && height == target_height`) and
/// opaque alpha BEFORE dropping the full-resolution `DynamicImage`, so padded
/// BC7 borders or mixed-alpha cutouts always fall back cleanly to the original
/// source. When a clean unpadded Hero mip is captured (or Mid is not wanted),
/// the 36–64 MiB `DynamicImage` is dropped immediately (`returned_source = None`).
pub type EncodedStillHeroWithPiggybacks = (
    DecodedBillboardImage,
    Option<EncodedBaseTile>,
    Option<CapturedHeroMip>,
    Option<DynamicImage>,
);

pub fn encode_still_billboard_surface_with_piggybacks(
    source: DynamicImage,
    max_texture_side: u32,
    format: BillboardTextureFormat,
    base_tile_bc1: Option<bool>,
    want_mid: bool,
) -> Result<EncodedStillHeroWithPiggybacks> {
    match source {
        DynamicImage::ImageRgb8(rgb) if format == BillboardTextureFormat::Bc7 => {
            let (decoded, base, captured_mid) = encode_still_rgb_to_bc7_with_piggybacks(
                &rgb,
                max_texture_side,
                base_tile_bc1,
                want_mid,
            )?;
            let fallback_source = if want_mid && captured_mid.is_none() {
                Some(DynamicImage::ImageRgb8(rgb))
            } else {
                None
            };
            Ok((decoded, base, captured_mid, fallback_source))
        }
        DynamicImage::ImageRgba8(rgba) => {
            if want_mid {
                let (decoded, base, captured_mid) = encode_still_rgba_with_piggybacks(
                    RgbaSource::Borrowed(&rgba),
                    max_texture_side,
                    format,
                    base_tile_bc1,
                    true,
                )?;
                let fallback_source = if captured_mid.is_none() {
                    Some(DynamicImage::ImageRgba8(rgba))
                } else {
                    None
                };
                Ok((decoded, base, captured_mid, fallback_source))
            } else {
                let (decoded, base, _) = encode_still_rgba_with_piggybacks(
                    RgbaSource::Owned(rgba),
                    max_texture_side,
                    format,
                    base_tile_bc1,
                    false,
                )?;
                Ok((decoded, base, None, None))
            }
        }
        other => {
            let rgba = other.into_rgba8();
            if want_mid {
                let (decoded, base, captured_mid) = encode_still_rgba_with_piggybacks(
                    RgbaSource::Borrowed(&rgba),
                    max_texture_side,
                    format,
                    base_tile_bc1,
                    true,
                )?;
                let fallback_source = if captured_mid.is_none() {
                    Some(DynamicImage::ImageRgba8(rgba))
                } else {
                    None
                };
                Ok((decoded, base, captured_mid, fallback_source))
            } else {
                let (decoded, base, _) = encode_still_rgba_with_piggybacks(
                    RgbaSource::Owned(rgba),
                    max_texture_side,
                    format,
                    base_tile_bc1,
                    false,
                )?;
                Ok((decoded, base, None, None))
            }
        }
    }
}

/// Fast path for [`encode_still_billboard_surface`] accepting an owned
/// [`DynamicImage`] directly so opaque `Rgb8` JPEGs/PNGs bypass RGBA8
/// expansion and owned `Rgba8` images move without cloning when unresized.
#[cfg(test)]
pub fn encode_still_billboard_surface_dynamic(
    source: DynamicImage,
    max_texture_side: u32,
    format: BillboardTextureFormat,
    base_tile_bc1: Option<bool>,
) -> Result<(DecodedBillboardImage, Option<EncodedBaseTile>)> {
    let (decoded, base, _, _) = encode_still_billboard_surface_with_piggybacks(
        source,
        max_texture_side,
        format,
        base_tile_bc1,
        false,
    )?;
    Ok((decoded, base))
}

enum RgbaSource<'a> {
    Owned(RgbaImage),
    Borrowed(&'a RgbaImage),
}

impl RgbaSource<'_> {
    fn as_ref(&self) -> &RgbaImage {
        match self {
            Self::Owned(img) => img,
            Self::Borrowed(img) => img,
        }
    }

    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Owned(img) => img.into_raw(),
            Self::Borrowed(img) => img.as_raw().to_vec(),
        }
    }
}

fn encode_still_rgb_to_bc7_with_piggybacks(
    source: &RgbImage,
    max_texture_side: u32,
    base_tile_bc1: Option<bool>,
    want_mid: bool,
) -> Result<(
    DecodedBillboardImage,
    Option<EncodedBaseTile>,
    Option<CapturedHeroMip>,
)> {
    let (source_width, source_height) = source.dimensions();
    if source_width == 0 || source_height == 0 {
        bail!("image has zero width or height");
    }
    let source_side = source_width.max(source_height);
    let target_side_limit = if max_texture_side == 0 {
        source_side
    } else {
        max_texture_side.max(1)
    };
    let side = block_aligned_side(source_side.min(target_side_limit));
    let unaligned_side = source_side.min(target_side_limit);
    let scale = unaligned_side as f32 / source_side as f32;
    let target_width = ((source_width as f32 * scale).round() as u32).clamp(1, side);
    let target_height = ((source_height as f32 * scale).round() as u32).clamp(1, side);

    let offset_x = block_aligned_down((side - target_width) / 2);
    let offset_y = block_aligned_down((side - target_height) / 2);
    let content_end_x = block_aligned_side(offset_x + target_width).min(side);
    let content_end_y = block_aligned_side(offset_y + target_height).min(side);
    let width = content_end_x - offset_x;
    let height = content_end_y - offset_y;

    // Hero mips are strictly unpadded ONLY when block alignment added zero border
    // replication (`width == target_width && height == target_height`). Require
    // `mip >= 1` to meet the unpadded axis floor so we never upsample a smaller mip.
    let unpadded = width == target_width && height == target_height;
    let mid_min_w = source_width.min(MID_TILE_SIDE);
    let mid_min_h = source_height.min(MID_TILE_SIDE);
    let can_capture_mid_mip = want_mid
        && unpadded
        && (target_width >> 1) >= mid_min_w
        && (target_height >> 1) >= mid_min_h;
    let can_capture_base_mip = base_tile_bc1.is_some()
        && unpadded
        && source_width >= BASE_TILE_SIDE
        && source_height >= BASE_TILE_SIDE
        && (target_width >> 1) >= BASE_TILE_SIDE
        && (target_height >> 1) >= BASE_TILE_SIDE;

    let capture_spec =
        (can_capture_mid_mip || can_capture_base_mip).then_some(HeroMipCaptureSpec {
            mid_min_w,
            mid_min_h,
            want_mid: can_capture_mid_mip,
            base_min_w: BASE_TILE_SIDE,
            base_min_h: BASE_TILE_SIDE,
            want_base: can_capture_base_mip,
        });

    let owned_fitted;
    let fitted_raw: &[u8] = if target_width == source_width && target_height == source_height {
        source.as_raw()
    } else {
        owned_fitted = resize_rgb_linear(
            source.as_raw(),
            source_width,
            source_height,
            target_width,
            target_height,
        );
        &owned_fitted
    };

    let texels = u64::from(width) * u64::from(height);
    let encode_start = Instant::now();
    let (pixels, mip_level_count, captures) = encode_rgb_bc7_mip_chain_capturing(
        fitted_raw,
        target_width,
        target_height,
        width,
        height,
        capture_spec.as_ref(),
    );
    let encode_nanos = encode_start.elapsed().as_nanos() as u64;
    let encode_tally = SurfaceEncodeTally {
        opaque_surfaces: 1,
        mixed_surfaces: 0,
        opaque_texels: texels,
        mixed_texels: 0,
        opaque_encode_nanos: encode_nanos,
        mixed_encode_nanos: 0,
    };

    let source_size = UVec2::new(source_width, source_height);
    let base_tile = base_tile_bc1.map(|use_bc1| {
        if let Some((mip_rgb, mw, mh)) = captures.base {
            encode_base_tile_from_rgb(&mip_rgb, mw, mh, source_size, use_bc1)
        } else {
            encode_base_tile_from_rgb(
                source.as_raw(),
                source_width,
                source_height,
                source_size,
                use_bc1,
            )
        }
    });

    let captured_mid = captures.mid.map(|(mip_rgb, mw, mh)| CapturedHeroMip::Rgb8 {
        pixels: mip_rgb,
        width: mw,
        height: mh,
        source_size,
    });

    Ok((
        DecodedBillboardImage {
            side,
            surface: Some(BillboardSurface {
                x: offset_x,
                y: offset_y,
                width,
                height,
                mip_level_count,
                pixels,
                format: BillboardTextureFormat::Bc7,
            }),
            encode_tally,
            video_source_size: None,
        },
        base_tile,
        captured_mid,
    ))
}

/// Encodes a decoded still image straight into its cropped block-aligned
/// surface without allocating a full transparent square canvas and copying the
/// content rectangle back out. Optionally piggybacks a Tier-0 base atlas tile
/// from the already-decoded pixels in the same worker pass.
#[cfg(test)]
pub fn encode_still_billboard_surface(
    source: RgbaImage,
    max_texture_side: u32,
    format: BillboardTextureFormat,
    base_tile_bc1: Option<bool>,
) -> Result<(DecodedBillboardImage, Option<EncodedBaseTile>)> {
    let (decoded, base, _) = encode_still_rgba_with_piggybacks(
        RgbaSource::Owned(source),
        max_texture_side,
        format,
        base_tile_bc1,
        false,
    )?;
    Ok((decoded, base))
}

fn encode_still_rgba_with_piggybacks(
    source: RgbaSource<'_>,
    max_texture_side: u32,
    format: BillboardTextureFormat,
    base_tile_bc1: Option<bool>,
    want_mid: bool,
) -> Result<(
    DecodedBillboardImage,
    Option<EncodedBaseTile>,
    Option<CapturedHeroMip>,
)> {
    let source_ref = source.as_ref();
    let (source_width, source_height) = source_ref.dimensions();
    if source_width == 0 || source_height == 0 {
        bail!("image has zero width or height");
    }

    let source_side = source_width.max(source_height);
    let target_side_limit = if max_texture_side == 0 {
        source_side
    } else {
        max_texture_side.max(1)
    };
    let side = block_aligned_side(source_side.min(target_side_limit));
    let unaligned_side = source_side.min(target_side_limit);
    let scale = unaligned_side as f32 / source_side as f32;
    let target_width = ((source_width as f32 * scale).round() as u32).clamp(1, side);
    let target_height = ((source_height as f32 * scale).round() as u32).clamp(1, side);

    let offset_x = block_aligned_down((side - target_width) / 2);
    let offset_y = block_aligned_down((side - target_height) / 2);
    let content_end_x = block_aligned_side(offset_x + target_width).min(side);
    let content_end_y = block_aligned_side(offset_y + target_height).min(side);
    let width = content_end_x - offset_x;
    let height = content_end_y - offset_y;

    let unpadded = width == target_width && height == target_height;
    let source_size = UVec2::new(source_width, source_height);
    let mid_min_w = source_width.min(MID_TILE_SIDE);
    let mid_min_h = source_height.min(MID_TILE_SIDE);
    let mid_dims_eligible = want_mid
        && unpadded
        && (target_width >> 1) >= mid_min_w
        && (target_height >> 1) >= mid_min_h;
    let base_dims_eligible = base_tile_bc1.is_some()
        && unpadded
        && source_width >= BASE_TILE_SIDE
        && source_height >= BASE_TILE_SIDE
        && (target_width >> 1) >= BASE_TILE_SIDE
        && (target_height >> 1) >= BASE_TILE_SIDE;
    // Only scan the full-resolution source alpha buffer when at least one
    // piggyback mip shortcut actually passed unpadded + dimension eligibility.
    let source_alpha = (mid_dims_eligible || base_dims_eligible)
        .then(|| classify_surface_alpha(source_ref.as_raw()));
    let source_opaque = source_alpha == Some(SurfaceAlpha::Opaque);
    let can_capture_mid_mip = mid_dims_eligible && source_opaque;
    let can_capture_base_mip = base_dims_eligible && source_opaque;

    // When Base cannot use a clean opaque unpadded Hero mip >= 1, compute Base
    // directly from the unpadded original source BEFORE consuming `source`.
    let fallback_base_tile = if !can_capture_base_mip {
        base_tile_bc1.map(|use_bc1| {
            encode_base_tile_from_rgba(
                source_ref.as_raw(),
                source_width,
                source_height,
                source_size,
                use_bc1,
            )
        })
    } else {
        None
    };

    let rgba = if target_width == source_width && target_height == source_height {
        if width == target_width && height == target_height {
            source.into_vec()
        } else {
            let packed = pack_edge_replicated_rgba(
                source_ref.as_raw(),
                target_width,
                target_height,
                width,
                height,
            );
            drop(source);
            packed
        }
    } else {
        let fitted = resize_rgba_linear(
            source_ref.as_raw(),
            source_width,
            source_height,
            target_width,
            target_height,
        );
        drop(source);
        if width == target_width && height == target_height {
            fitted
        } else {
            pack_edge_replicated_rgba(&fitted, target_width, target_height, width, height)
        }
    };

    let alpha = match source_alpha {
        Some(SurfaceAlpha::Opaque) => SurfaceAlpha::Opaque,
        Some(SurfaceAlpha::Mixed)
            if target_width == source_width
                && target_height == source_height
                && width == target_width
                && height == target_height =>
        {
            SurfaceAlpha::Mixed
        }
        _ => classify_surface_alpha(&rgba),
    };
    let capture_spec =
        (can_capture_mid_mip || can_capture_base_mip).then_some(HeroMipCaptureSpec {
            mid_min_w,
            mid_min_h,
            want_mid: can_capture_mid_mip,
            base_min_w: BASE_TILE_SIDE,
            base_min_h: BASE_TILE_SIDE,
            want_base: can_capture_base_mip,
        });

    let texels = u64::from(width) * u64::from(height);
    let encode_start = Instant::now();
    let (pixels, mip_level_count, captures) =
        encode_rgba_mip_chain_capturing(rgba, width, height, format, alpha, capture_spec.as_ref());
    let encode_nanos = encode_start.elapsed().as_nanos() as u64;
    let mut encode_tally = SurfaceEncodeTally::default();
    match alpha {
        SurfaceAlpha::Opaque => {
            encode_tally.opaque_surfaces += 1;
            encode_tally.opaque_texels += texels;
            encode_tally.opaque_encode_nanos += encode_nanos;
        }
        SurfaceAlpha::Mixed => {
            encode_tally.mixed_surfaces += 1;
            encode_tally.mixed_texels += texels;
            encode_tally.mixed_encode_nanos += encode_nanos;
        }
    }

    let base_tile = match (fallback_base_tile, base_tile_bc1) {
        (Some(tile), _) => Some(tile),
        (None, Some(use_bc1)) => {
            debug_assert!(
                captures.base.is_some(),
                "expected guaranteed Hero base mip capture"
            );
            captures.base.map(|(mip_rgba, mw, mh)| {
                encode_base_tile_from_rgba(&mip_rgba, mw, mh, source_size, use_bc1)
            })
        }
        (None, None) => None,
    };

    let captured_mid = captures
        .mid
        .map(|(mip_rgba, mw, mh)| CapturedHeroMip::Rgba8 {
            pixels: mip_rgba,
            width: mw,
            height: mh,
            source_size,
        });

    Ok((
        DecodedBillboardImage {
            side,
            surface: Some(BillboardSurface {
                x: offset_x,
                y: offset_y,
                width,
                height,
                mip_level_count,
                pixels,
                format,
            }),
            encode_tally,
            video_source_size: None,
        },
        base_tile,
        captured_mid,
    ))
}

/// Builds an [`EncodedBaseTile`] directly from an already-decoded [`DynamicImage`],
/// avoiding full-image RGBA8 expansion on `Rgb8` JPEGs/PNGs.
pub fn encode_base_tile_from_dynamic(
    source: &DynamicImage,
    use_bc1: bool,
) -> Option<EncodedBaseTile> {
    let (w, h) = (source.width(), source.height());
    if w == 0 || h == 0 {
        return None;
    }
    match source {
        DynamicImage::ImageRgb8(rgb) => Some(encode_base_tile_from_rgb(
            rgb.as_raw(),
            w,
            h,
            UVec2::new(w, h),
            use_bc1,
        )),
        DynamicImage::ImageRgba8(rgba) => Some(encode_base_tile_from_rgba(
            rgba.as_raw(),
            w,
            h,
            UVec2::new(w, h),
            use_bc1,
        )),
        other => {
            let rgba = other.to_rgba8();
            Some(encode_base_tile_from_rgba(
                rgba.as_raw(),
                w,
                h,
                UVec2::new(w, h),
                use_bc1,
            ))
        }
    }
}

/// Builds an opaque [`EncodedBaseTile`] straight from a 3-channel RGB8 buffer
/// without allocating a full-resolution RGBA8 copy.
pub fn encode_base_tile_from_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    source_size: UVec2,
    use_bc1: bool,
) -> EncodedBaseTile {
    debug_assert_eq!(rgb.len(), width as usize * height as usize * 3);
    let mip0 = resample_rgb_to_base_tile_rgba(rgb, width, height);
    encode_base_tile_mip_chain(mip0, false, source_size, use_bc1)
}

/// Builds an [`EncodedBaseTile`] directly from an already-decoded RGBA buffer
/// (stretching the image to fill the 128x128 tile so no letterbox padding is
/// encoded, while retaining `source_size` for aspect-accurate GPU quads).
pub fn encode_base_tile_from_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    source_size: UVec2,
    use_bc1: bool,
) -> EncodedBaseTile {
    debug_assert_eq!(rgba.len(), width as usize * height as usize * 4);
    let mip0 = resample_to_base_tile_rgba(rgba, width, height);
    let has_alpha = mip0
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[3] < BASE_TILE_ALPHA_CUTOFF);
    encode_base_tile_mip_chain(mip0, has_alpha, source_size, use_bc1)
}

fn encode_base_tile_mip_chain(
    mut mip0: Vec<u8>,
    has_alpha: bool,
    source_size: UVec2,
    use_bc1: bool,
) -> EncodedBaseTile {
    let mut mips = vec![0u8; EncodedBaseTile::expected_byte_len(use_bc1)];
    let mut mip_scratch = Vec::with_capacity((BASE_TILE_SIDE as usize / 2).pow(2) * 4);
    let mut current_side = BASE_TILE_SIDE;

    for mip in 0..BASE_TILE_MIP_LEVELS {
        let (offset, len) = base_tile_mip_byte_range(mip, use_bc1);
        let current_rgba: &[u8] = if mip == 0 { &mip0 } else { &mip_scratch };
        if use_bc1 {
            let surface = RgbaSurface {
                width: current_side,
                height: current_side,
                stride: current_side * 4,
                data: current_rgba,
            };
            let dst = &mut mips[offset..offset + len];
            bc1::compress_blocks_into(&surface, dst);
            if has_alpha {
                patch_bc1_punchthrough_alpha(current_rgba, current_side, dst);
            }
        } else {
            mips[offset..offset + len].copy_from_slice(current_rgba);
        }

        if mip + 1 < BASE_TILE_MIP_LEVELS {
            let next_side = current_side / 2;
            if mip == 0 {
                downsample_halve_rgba(&mip0, current_side, &mut mip_scratch);
            } else {
                downsample_halve_rgba(&mip_scratch, current_side, &mut mip0);
                std::mem::swap(&mut mip0, &mut mip_scratch);
            }
            current_side = next_side;
        }
    }

    // Coarsest mip (4x4 = 16 pixels) sits in `mip_scratch`; average it for the
    // instance buffer's packed color fallback.
    let avg_rgba = average_rgba_pixels(&mip_scratch);

    EncodedBaseTile {
        source_size: UVec2::new(source_size.x.max(1), source_size.y.max(1)),
        avg_rgba,
        has_alpha,
        bc1: use_bc1,
        mips,
    }
}

/// Encodes a [`DecodedImage`] (such as a video still or generated status tile)
/// into an [`EncodedBaseTile`], cropping out any transparent letterbox margin.
pub fn encode_base_tile_from_decoded(
    decoded: &DecodedImage,
    source_size: Option<UVec2>,
    use_bc1: bool,
) -> Option<EncodedBaseTile> {
    let (content, true_size) = atlas_content_geometry(decoded, source_size);
    if content.is_empty() {
        return None;
    }
    let width = content.width();
    let height = content.height();
    if content.min == UVec2::ZERO && decoded.rgba.len() == width as usize * height as usize * 4 {
        return Some(encode_base_tile_from_rgba(
            &decoded.rgba,
            width,
            height,
            true_size,
            use_bc1,
        ));
    }
    let stride = decoded.stride();
    let row_bytes = width as usize * 4;
    let mut cropped = Vec::with_capacity(row_bytes * height as usize);
    for row in content.min.y..content.max.y {
        let start = row as usize * stride + content.min.x as usize * 4;
        cropped.extend_from_slice(&decoded.rgba[start..start + row_bytes]);
    }
    Some(encode_base_tile_from_rgba(
        &cropped, width, height, true_size, use_bc1,
    ))
}

/// Encodes an [`EncodedMidTile`] directly from an unpadded opaque intermediate
/// mip captured during Hero mip-chain generation.
pub fn encode_mid_tile_from_captured_mip(mip: &CapturedHeroMip, use_bc7: bool) -> EncodedMidTile {
    match mip {
        CapturedHeroMip::Rgb8 {
            pixels,
            width,
            height,
            source_size,
        } => encode_mid_tile_from_rgb(pixels, *width, *height, *source_size, use_bc7),
        CapturedHeroMip::Rgba8 {
            pixels,
            width,
            height,
            source_size,
        } => encode_mid_tile_from_rgba(pixels, *width, *height, *source_size, use_bc7),
    }
}

/// Builds an [`EncodedMidTile`] and an optional piggybacked [`EncodedBaseTile`]
/// from an already-decoded [`DynamicImage`].
///
/// Reuses Mid's linear-light `128x128` `mip 2` for Base ONLY when both source
/// axes are `>= 512` AND the original source content is strictly opaque (zero
/// mixed alpha, preserving exact `BASE_TILE_ALPHA_CUTOFF` cutouts); otherwise
/// falls back to direct area resampling for Base.
pub fn encode_mid_and_optional_base_tile_from_dynamic(
    source: &DynamicImage,
    use_bc7: bool,
    piggyback_base_bc1: Option<bool>,
) -> (Option<EncodedMidTile>, Option<EncodedBaseTile>) {
    encode_mid_and_optional_base_tile_from_dynamic_cancellable(
        source,
        use_bc7,
        piggyback_base_bc1,
        || false,
    )
}

/// Like [`encode_mid_and_optional_base_tile_from_dynamic`], checking
/// `is_cancelled` before Mid BC7 compression and between Mid and Base encoding
/// so cancelled tasks abort promptly without wasting Base encode work.
pub fn encode_mid_and_optional_base_tile_from_dynamic_cancellable(
    source: &DynamicImage,
    use_bc7: bool,
    piggyback_base_bc1: Option<bool>,
    is_cancelled: impl Fn() -> bool,
) -> (Option<EncodedMidTile>, Option<EncodedBaseTile>) {
    let (w, h) = (source.width(), source.height());
    if w == 0 || h == 0 || is_cancelled() {
        return (None, None);
    }
    let source_size = UVec2::new(w, h);
    let allow_mip2_shortcut = w >= MID_TILE_SIDE && h >= MID_TILE_SIDE;
    match source {
        DynamicImage::ImageRgb8(rgb) => {
            let mip0 = resample_rgb_to_tile_rgba(rgb.as_raw(), w, h, MID_TILE_SIDE);
            let (mid, shortcut_base) = encode_mid_tile_mip_chain_with_base(
                mip0,
                false,
                SurfaceAlpha::Opaque,
                source_size,
                use_bc7,
                if allow_mip2_shortcut {
                    piggyback_base_bc1
                } else {
                    None
                },
                &is_cancelled,
            );
            let base = if is_cancelled() {
                None
            } else {
                shortcut_base.or_else(|| {
                    piggyback_base_bc1
                        .map(|bc1| encode_base_tile_from_rgb(rgb.as_raw(), w, h, source_size, bc1))
                })
            };
            (mid, base)
        }
        DynamicImage::ImageRgba8(rgba) => encode_mid_and_optional_base_from_rgba_slice(
            rgba.as_raw(),
            w,
            h,
            source_size,
            use_bc7,
            piggyback_base_bc1,
            true,
            &is_cancelled,
        ),
        other => {
            let rgba = other.to_rgba8();
            encode_mid_and_optional_base_from_rgba_slice(
                rgba.as_raw(),
                w,
                h,
                source_size,
                use_bc7,
                piggyback_base_bc1,
                true,
                &is_cancelled,
            )
        }
    }
}

fn encode_mid_and_optional_base_from_rgba_slice(
    rgba: &[u8],
    w: u32,
    h: u32,
    source_size: UVec2,
    use_bc7: bool,
    piggyback_base_bc1: Option<bool>,
    original_unresized_source: bool,
    is_cancelled: &dyn Fn() -> bool,
) -> (Option<EncodedMidTile>, Option<EncodedBaseTile>) {
    if is_cancelled() {
        return (None, None);
    }
    // Check opacity on the ORIGINAL unresampled source content BEFORE
    // resampling to 512^2 so a 1024x1024 source with an alpha=254 texel cannot
    // round to 255 at 512^2 and falsely take the opaque-only Mid mip 2 shortcut.
    // Pre-scaled inputs (such as FFmpeg 512px video stills) pass
    // `original_unresized_source = false` so they always take the direct Base path.
    let source_opaque = original_unresized_source
        && piggyback_base_bc1.is_some()
        && w >= MID_TILE_SIDE
        && h >= MID_TILE_SIDE
        && classify_surface_alpha(rgba) == SurfaceAlpha::Opaque;
    let mip0 = resample_to_tile_rgba(rgba, w, h, MID_TILE_SIDE);
    let surface_alpha = if source_opaque {
        SurfaceAlpha::Opaque
    } else {
        classify_surface_alpha(&mip0)
    };
    let has_alpha = surface_alpha != SurfaceAlpha::Opaque
        && mip0
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] < BASE_TILE_ALPHA_CUTOFF);
    // Strict quality guard: only reuse Mid mip 2 for Base when BOTH content
    // axes are `>= 512` AND the original source is strictly opaque (no mixed alpha).
    let allow_mip2_shortcut = source_opaque && surface_alpha == SurfaceAlpha::Opaque;
    let (mid, shortcut_base) = encode_mid_tile_mip_chain_with_base(
        mip0,
        has_alpha,
        surface_alpha,
        source_size,
        use_bc7,
        if allow_mip2_shortcut {
            piggyback_base_bc1
        } else {
            None
        },
        is_cancelled,
    );
    let base = if is_cancelled() {
        None
    } else {
        shortcut_base.or_else(|| {
            piggyback_base_bc1.map(|bc1| encode_base_tile_from_rgba(rgba, w, h, source_size, bc1))
        })
    };
    (mid, base)
}

/// Builds an [`EncodedMidTile`] (512x512 BC7 or RGBA8 with 8 linear-light mips)
/// directly from an already-decoded [`DynamicImage`], avoiding full-image RGBA8
/// expansion on `Rgb8` JPEGs/PNGs.
pub fn encode_mid_tile_from_dynamic(
    source: &DynamicImage,
    use_bc7: bool,
) -> Option<EncodedMidTile> {
    encode_mid_and_optional_base_tile_from_dynamic(source, use_bc7, None).0
}

/// Builds an opaque [`EncodedMidTile`] straight from a 3-channel RGB8 buffer
/// without allocating a full-resolution RGBA8 copy.
pub fn encode_mid_tile_from_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    source_size: UVec2,
    use_bc7: bool,
) -> EncodedMidTile {
    debug_assert_eq!(rgb.len(), width as usize * height as usize * 3);
    let mip0 = resample_rgb_to_tile_rgba(rgb, width, height, MID_TILE_SIDE);
    encode_mid_tile_mip_chain_with_base(
        mip0,
        false,
        SurfaceAlpha::Opaque,
        source_size,
        use_bc7,
        None,
        &|| false,
    )
    .0
    .expect("uncancelled encode produces mid tile")
}

/// Builds an [`EncodedMidTile`] directly from an already-decoded RGBA buffer
/// (stretching the image to fill the 512x512 tile so no letterbox padding is
/// encoded, while retaining `source_size` for aspect-accurate GPU quads).
pub fn encode_mid_tile_from_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    source_size: UVec2,
    use_bc7: bool,
) -> EncodedMidTile {
    debug_assert_eq!(rgba.len(), width as usize * height as usize * 4);
    let mip0 = resample_to_tile_rgba(rgba, width, height, MID_TILE_SIDE);
    let surface_alpha = classify_surface_alpha(&mip0);
    let has_alpha = surface_alpha != SurfaceAlpha::Opaque
        && mip0
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] < BASE_TILE_ALPHA_CUTOFF);
    encode_mid_tile_mip_chain_with_base(
        mip0,
        has_alpha,
        surface_alpha,
        source_size,
        use_bc7,
        None,
        &|| false,
    )
    .0
    .expect("uncancelled encode produces mid tile")
}

fn encode_mid_tile_mip_chain_with_base(
    mip0: Vec<u8>,
    has_alpha: bool,
    surface_alpha: SurfaceAlpha,
    source_size: UVec2,
    use_bc7: bool,
    shortcut_base_bc1: Option<bool>,
    is_cancelled: &dyn Fn() -> bool,
) -> (Option<EncodedMidTile>, Option<EncodedBaseTile>) {
    // Build the 8-level linear-light RGBA mip pyramid first (512 -> 4, ~1.33 MiB
    // total) so an eligible opaque Base piggyback encodes from `mip 2` (128x128)
    // without re-scanning the full source.
    let mut rgba_mips: Vec<Vec<u8>> = Vec::with_capacity(MID_TILE_MIP_LEVELS as usize);
    rgba_mips.push(mip0);
    let mut side = MID_TILE_SIDE;
    for _ in 1..MID_TILE_MIP_LEVELS {
        let mut next = Vec::with_capacity((side as usize / 2).pow(2) * 4);
        downsample_halve_rgba(rgba_mips.last().unwrap(), side, &mut next);
        rgba_mips.push(next);
        side /= 2;
    }

    if is_cancelled() {
        return (None, None);
    }

    let mut mips = vec![0u8; EncodedMidTile::expected_byte_len(use_bc7)];
    let bc7_settings = match surface_alpha {
        SurfaceAlpha::Opaque => bc7::opaque_ultra_fast_settings(),
        SurfaceAlpha::Mixed => bc7::alpha_ultra_fast_settings(),
    };
    for mip in 0..MID_TILE_MIP_LEVELS {
        if is_cancelled() {
            return (None, None);
        }
        let current_side = mid_tile_mip_side(mip);
        let (offset, len) = mid_tile_mip_byte_range(mip, use_bc7);
        let current_rgba = &rgba_mips[mip as usize];
        if use_bc7 {
            let surface = RgbaSurface {
                width: current_side,
                height: current_side,
                stride: current_side * 4,
                data: current_rgba,
            };
            let dst = &mut mips[offset..offset + len];
            bc7::compress_blocks_into(&bc7_settings, &surface, dst);
        } else {
            mips[offset..offset + len].copy_from_slice(current_rgba);
        }
    }

    let avg_rgba = average_rgba_pixels(rgba_mips.last().unwrap());
    let mid_tile = EncodedMidTile {
        source_size: UVec2::new(source_size.x.max(1), source_size.y.max(1)),
        avg_rgba,
        has_alpha,
        bc7: use_bc7,
        mips,
    };

    if is_cancelled() {
        return (Some(mid_tile), None);
    }

    let base_tile = shortcut_base_bc1.map(|use_bc1| {
        debug_assert_eq!(surface_alpha, SurfaceAlpha::Opaque);
        debug_assert_eq!(
            rgba_mips[2].len(),
            BASE_TILE_SIDE as usize * BASE_TILE_SIDE as usize * 4
        );
        // Recompute Base's own 6-mip chain and `avg_rgba` directly from Mid `mip 2`.
        encode_base_tile_mip_chain(rgba_mips[2].clone(), false, source_size, use_bc1)
    });

    (Some(mid_tile), base_tile)
}

/// Encodes a [`DecodedImage`] (such as a video still) into an [`EncodedMidTile`]
/// and an optional piggybacked [`EncodedBaseTile`], always cropping any
/// transparent letterbox margin at mip 0 with the exact same aspect/crop
/// contract as [`encode_base_tile_from_decoded`].
pub fn encode_mid_and_optional_base_tile_from_decoded(
    decoded: &DecodedImage,
    source_size: Option<UVec2>,
    use_bc7: bool,
    piggyback_base_bc1: Option<bool>,
) -> (Option<EncodedMidTile>, Option<EncodedBaseTile>) {
    encode_mid_and_optional_base_tile_from_decoded_cancellable(
        decoded,
        source_size,
        use_bc7,
        piggyback_base_bc1,
        || false,
    )
}

/// Like [`encode_mid_and_optional_base_tile_from_decoded`], checking
/// `is_cancelled` before Mid BC7 compression and between Mid and Base encoding.
pub fn encode_mid_and_optional_base_tile_from_decoded_cancellable(
    decoded: &DecodedImage,
    source_size: Option<UVec2>,
    use_bc7: bool,
    piggyback_base_bc1: Option<bool>,
    is_cancelled: impl Fn() -> bool,
) -> (Option<EncodedMidTile>, Option<EncodedBaseTile>) {
    if is_cancelled() {
        return (None, None);
    }
    let (content, true_size) = atlas_content_geometry(decoded, source_size);
    if content.is_empty() {
        return (None, None);
    }
    let width = content.width();
    let height = content.height();
    if content.min == UVec2::ZERO && decoded.rgba.len() == width as usize * height as usize * 4 {
        // Decoded video frames may already have been pre-scaled (up or down) by
        // FFmpeg before reaching us, so original source opacity and pre-scale
        // dimensions are unknown — always use the direct Base path.
        return encode_mid_and_optional_base_from_rgba_slice(
            &decoded.rgba,
            width,
            height,
            true_size,
            use_bc7,
            piggyback_base_bc1,
            false,
            &is_cancelled,
        );
    }
    let stride = decoded.stride();
    let row_bytes = width as usize * 4;
    let mut cropped = Vec::with_capacity(row_bytes * height as usize);
    for row in content.min.y..content.max.y {
        let start = row as usize * stride + content.min.x as usize * 4;
        cropped.extend_from_slice(&decoded.rgba[start..start + row_bytes]);
    }
    encode_mid_and_optional_base_from_rgba_slice(
        &cropped,
        width,
        height,
        true_size,
        use_bc7,
        piggyback_base_bc1,
        false,
        &is_cancelled,
    )
}

/// Encodes a [`DecodedImage`] (such as a video still) into an
/// [`EncodedMidTile`], cropping out any transparent letterbox margin with the
/// exact same aspect/crop contract as [`encode_base_tile_from_decoded`].
pub fn encode_mid_tile_from_decoded(
    decoded: &DecodedImage,
    source_size: Option<UVec2>,
    use_bc7: bool,
) -> Option<EncodedMidTile> {
    encode_mid_and_optional_base_tile_from_decoded(decoded, source_size, use_bc7, None).0
}

/// Exact IEC 61966-2-1 sRGB `u8` -> linear `u16` (`0..=65535`) lookup table.
///
/// Using linear light for all image downsampling and mip generation preserves
/// physical luminance across high-contrast detail (e.g., averaging black and
/// white yields sRGB 188 instead of 128), preventing brightness jumps between
/// Tier-0 base tiles and Hero billboards.
static SRGB_TO_LINEAR_U16: LazyLock<[u16; 256]> = LazyLock::new(|| {
    let mut lut = [0u16; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let s = i as f64 / 255.0;
        let lin = if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        };
        *slot = (lin * 65_535.0).round().clamp(0.0, 65_535.0) as u16;
    }
    lut
});

/// Exact IEC 61966-2-1 linear `u14` (`0..=16384`, 16 KiB L1-resident) -> sRGB
/// `u8` lookup table. Round-trips every `0..=255` value from
/// [`SRGB_TO_LINEAR_U16`] bit-exactly.
static LINEAR_U14_TO_SRGB: LazyLock<[u8; 16_385]> = LazyLock::new(|| {
    let mut lut = [0u8; 16_385];
    for (i, slot) in lut.iter_mut().enumerate() {
        let lin = i as f64 / 16_384.0;
        let s = if lin <= 0.003_130_8 {
            lin * 12.92
        } else {
            1.055 * lin.powf(1.0 / 2.4) - 0.055
        };
        *slot = (s * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut
});

#[inline]
fn linear_u16_to_srgb(lin_u16: u64, lin_to_srgb: &[u8; 16_385]) -> u8 {
    let idx = ((lin_u16.min(65_535) + 2) >> 2) as usize;
    lin_to_srgb[idx]
}

use spatial_api::resample::{
    downsample_rgba8_linear_antiring as resize_rgba_linear, downsample_rgba8_linear_antiring_into,
    downsample_rows_linear_antiring, srgb_u8_to_linear_lut,
};

/// Read opaque RGB one row at a time, including the repeated edge texels
/// of a block-aligned mip. No full-size RGBA copy of the source is needed.
fn resample_rgb(src: &[u8], width: u32, height: u32, padded: UVec2, dst: UVec2) -> Vec<u8> {
    let lut = srgb_u8_to_linear_lut();
    let stride = width as usize * 3;
    downsample_rows_linear_antiring(padded.x, padded.y, dst.x, dst.y, |y, row| {
        let start = y.min(height - 1) as usize * stride;
        let pixels = src[start..start + stride].as_chunks::<3>().0;
        for (out, &[r, g, b]) in row.iter_mut().zip(pixels) {
            *out = [lut[r as usize], lut[g as usize], lut[b as usize], 1.0];
        }
        let last = row[width as usize - 1];
        row[width as usize..].fill(last);
    })
}

fn downsample_mip_rgb_from_clamped(
    src: &[u8],
    width: u32,
    height: u32,
    aligned_w: u32,
    aligned_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let mut rgba = resample_rgb(
        src,
        width,
        height,
        UVec2::new(aligned_w, aligned_h),
        UVec2::new(dst_w, dst_h),
    );
    for px in 0..rgba.len() / 4 {
        rgba.copy_within(px * 4..px * 4 + 3, px * 3);
    }
    rgba.truncate(rgba.len() / 4 * 3);
    rgba
}

fn resize_rgb_linear(src: &[u8], width: u32, height: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    downsample_mip_rgb_from_clamped(src, width, height, width, height, dst_w, dst_h)
}

fn pack_edge_replicated_rgba(
    src: &[u8],
    target_width: u32,
    target_height: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let src_row_bytes = target_width as usize * 4;
    let dst_row_bytes = width as usize * 4;
    let mut rgba = vec![0u8; dst_row_bytes * height as usize];
    for y in 0..target_height as usize {
        let src_start = y * src_row_bytes;
        let dst_start = y * dst_row_bytes;
        rgba[dst_start..dst_start + src_row_bytes]
            .copy_from_slice(&src[src_start..src_start + src_row_bytes]);
        let last_pixel = [
            src[src_start + src_row_bytes - 4],
            src[src_start + src_row_bytes - 3],
            src[src_start + src_row_bytes - 2],
            src[src_start + src_row_bytes - 1],
        ];
        for x in target_width as usize..width as usize {
            let p = dst_start + x * 4;
            rgba[p..p + 4].copy_from_slice(&last_pixel);
        }
    }
    let last_row_start = (target_height as usize - 1) * dst_row_bytes;
    for y in target_height as usize..height as usize {
        let dst_start = y * dst_row_bytes;
        rgba.copy_within(last_row_start..last_row_start + dst_row_bytes, dst_start);
    }
    rgba
}

fn resample_rgb_to_base_tile_rgba(src: &[u8], src_w: u32, src_h: u32) -> Vec<u8> {
    resample_rgb_to_tile_rgba(src, src_w, src_h, BASE_TILE_SIDE)
}

fn resample_rgb_to_tile_rgba(src: &[u8], w: u32, h: u32, side: u32) -> Vec<u8> {
    resample_rgb(src, w, h, UVec2::new(w, h), UVec2::splat(side))
}

fn resample_to_base_tile_rgba(src: &[u8], src_w: u32, src_h: u32) -> Vec<u8> {
    resample_to_tile_rgba(src, src_w, src_h, BASE_TILE_SIDE)
}

fn resample_to_tile_rgba(src: &[u8], w: u32, h: u32, side: u32) -> Vec<u8> {
    resize_rgba_linear(src, w, h, side, side)
}

fn downsample_halve_rgba(src: &[u8], side: u32, dst: &mut Vec<u8>) {
    let half = side / 2;
    dst.resize((half * half * 4) as usize, 0);
    downsample_rgba8_linear_antiring_into(src, side, side, half, half, dst);
}

fn average_rgba_pixels(rgba: &[u8]) -> [u8; 4] {
    let pixels = rgba.as_chunks::<4>().0;
    if pixels.is_empty() {
        return [0, 0, 0, 255];
    }
    let srgb_to_lin = &*SRGB_TO_LINEAR_U16;
    let lin_to_srgb = &*LINEAR_U14_TO_SRGB;
    let mut r = 0u64;
    let mut g = 0u64;
    let mut b = 0u64;
    let mut a_sum = 0u64;
    let count = pixels.len() as u64;
    for p in pixels {
        let a = u64::from(p[3]);
        r += u64::from(srgb_to_lin[p[0] as usize]) * a;
        g += u64::from(srgb_to_lin[p[1] as usize]) * a;
        b += u64::from(srgb_to_lin[p[2] as usize]) * a;
        a_sum += a;
    }
    let avg_a = ((a_sum + count / 2) / count).min(255) as u8;
    if a_sum == 0 {
        return [0, 0, 0, 0];
    }
    let half = a_sum / 2;
    [
        linear_u16_to_srgb((r + half) / a_sum, lin_to_srgb),
        linear_u16_to_srgb((g + half) / a_sum, lin_to_srgb),
        linear_u16_to_srgb((b + half) / a_sum, lin_to_srgb),
        avg_a,
    ]
}

#[inline]
fn pack_rgb565(r: u8, g: u8, b: u8) -> u16 {
    let r5 = ((u16::from(r) * 31 + 127) / 255) & 0x1F;
    let g6 = ((u16::from(g) * 63 + 127) / 255) & 0x3F;
    let b5 = ((u16::from(b) * 31 + 127) / 255) & 0x1F;
    (r5 << 11) | (g6 << 5) | b5
}

#[inline]
fn unpack_rgb565(c: u16) -> [i32; 3] {
    let r5 = ((c >> 11) & 0x1F) as i32;
    let g6 = ((c >> 5) & 0x3F) as i32;
    let b5 = (c & 0x1F) as i32;
    [
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    ]
}

/// Re-encodes only the 4x4 BC1 blocks that contain transparent texels
/// (`alpha < BASE_TILE_ALPHA_CUTOFF`) into BC1 3-color + 1-bit punch-through
/// alpha mode (`c0 <= c1`, index `3` = transparent). Fully opaque blocks retain
/// the ISPC 4-color encoding untouched.
fn patch_bc1_punchthrough_alpha(rgba: &[u8], side: u32, blocks: &mut [u8]) {
    let blocks_per_row = (side / 4) as usize;
    let stride = side as usize * 4;
    for by in 0..blocks_per_row {
        for bx in 0..blocks_per_row {
            let mut has_transparent = false;
            let mut opaque_count = 0u32;
            let mut min_rgb = [255u8; 3];
            let mut max_rgb = [0u8; 3];
            let mut texels = [[0u8; 4]; 16];

            for py in 0..4usize {
                let row = (by * 4 + py) * stride + bx * 16;
                for px in 0..4usize {
                    let p = [
                        rgba[row + px * 4],
                        rgba[row + px * 4 + 1],
                        rgba[row + px * 4 + 2],
                        rgba[row + px * 4 + 3],
                    ];
                    texels[py * 4 + px] = p;
                    if p[3] < BASE_TILE_ALPHA_CUTOFF {
                        has_transparent = true;
                    } else {
                        opaque_count += 1;
                        for c in 0..3 {
                            min_rgb[c] = min_rgb[c].min(p[c]);
                            max_rgb[c] = max_rgb[c].max(p[c]);
                        }
                    }
                }
            }
            if !has_transparent {
                continue;
            }
            let block_offset = (by * blocks_per_row + bx) * 8;
            if opaque_count == 0 {
                blocks[block_offset..block_offset + 4].copy_from_slice(&[0, 0, 0, 0]);
                blocks[block_offset + 4..block_offset + 8]
                    .copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
                continue;
            }
            let mut c0 = pack_rgb565(min_rgb[0], min_rgb[1], min_rgb[2]);
            let mut c1 = pack_rgb565(max_rgb[0], max_rgb[1], max_rgb[2]);
            if c0 > c1 {
                std::mem::swap(&mut c0, &mut c1);
            }
            let p0 = unpack_rgb565(c0);
            let p1 = unpack_rgb565(c1);
            let p2 = [
                (p0[0] + p1[0]) / 2,
                (p0[1] + p1[1]) / 2,
                (p0[2] + p1[2]) / 2,
            ];
            let palette = [p0, p1, p2];
            let mut indices = 0u32;
            for (i, texel) in texels.iter().enumerate() {
                let idx = if texel[3] < BASE_TILE_ALPHA_CUTOFF {
                    3u32
                } else {
                    let mut best = 0u32;
                    let mut best_err = i32::MAX;
                    for (cand_idx, cand) in palette.iter().enumerate() {
                        let dr = i32::from(texel[0]) - cand[0];
                        let dg = i32::from(texel[1]) - cand[1];
                        let db = i32::from(texel[2]) - cand[2];
                        let err = dr * dr + dg * dg + db * db;
                        if err < best_err {
                            best_err = err;
                            best = cand_idx as u32;
                        }
                    }
                    best
                };
                indices |= idx << (i * 2);
            }
            blocks[block_offset..block_offset + 2].copy_from_slice(&c0.to_le_bytes());
            blocks[block_offset + 2..block_offset + 4].copy_from_slice(&c1.to_le_bytes());
            blocks[block_offset + 4..block_offset + 8].copy_from_slice(&indices.to_le_bytes());
        }
    }
}

#[cfg(test)]
fn fit_rgba_to_square(source: RgbaImage, max_texture_side: u32) -> Result<DecodedImage> {
    let (source_width, source_height) = source.dimensions();
    if source_width == 0 || source_height == 0 {
        bail!("image has zero width or height");
    }

    let source_side = source_width.max(source_height);
    let target_side_limit = if max_texture_side == 0 {
        source_side
    } else {
        max_texture_side.max(1)
    };
    // Block compression encodes 4x4 texel blocks, so a square whose side is
    // not a multiple of 4 has no valid encoding for its last row/column. 21%
    // of a sampled catalog is in that state. Rounding *up* is free here: the
    // image is centred on a transparent canvas below, so the at-most-3px of
    // extra padding is invisible, and quad geometry is derived from the side
    // rather than assuming it.
    let side = block_aligned_side(source_side.min(target_side_limit));
    // Scale to the *unaligned* side so alignment padding never enlarges the
    // image itself — it only widens the transparent margin around it.
    let unaligned_side = source_side.min(target_side_limit);
    let scale = unaligned_side as f32 / source_side as f32;
    let target_width = ((source_width as f32 * scale).round() as u32).clamp(1, side);
    let target_height = ((source_height as f32 * scale).round() as u32).clamp(1, side);

    let fitted = if target_width == source_width && target_height == source_height {
        source
    } else {
        let down = resize_rgba_linear(
            source.as_raw(),
            source_width,
            source_height,
            target_width,
            target_height,
        );
        RgbaImage::from_raw(target_width, target_height, down)
            .expect("resize_rgba_linear matches target dimensions")
    };
    let mut canvas = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 0]));
    // Snap the centring offset to a block boundary. The surface is cropped
    // to the content rectangle and must start on a block boundary to be
    // encodable; an image starting mid-block would force the crop outward
    // into the padding, carrying transparency into the surface and costing
    // the 5.2x slower alpha-aware preset. Shifting by up to 3px within the
    // image's own margin is invisible.
    let offset_x = block_aligned_down((side - target_width) / 2);
    let offset_y = block_aligned_down((side - target_height) / 2);
    image::imageops::overlay(
        &mut canvas,
        &fitted,
        i64::from(offset_x),
        i64::from(offset_y),
    );

    // The image's far edge can still end mid-block when its own dimensions
    // are not multiples of 4 — 41% of a sampled catalog. Rather than let the
    // surface extend into transparent padding (which would force the 5.2x
    // slower alpha-aware BC7 preset for the whole image), extend the image's
    // own edge texels across that at-most-3px sliver. The surface stays
    // fully opaque, and the visible cost is a 3px edge repeat on a >=900px
    // image.
    let content_end_x = block_aligned_side(offset_x + target_width).min(side);
    let content_end_y = block_aligned_side(offset_y + target_height).min(side);
    replicate_edges_into(
        &mut canvas,
        URect::new(
            offset_x,
            offset_y,
            offset_x + target_width,
            offset_y + target_height,
        ),
        UVec2::new(content_end_x, content_end_y),
    );

    Ok(DecodedImage {
        side,
        rgba: canvas.into_raw(),
        content: URect::new(offset_x, offset_y, content_end_x, content_end_y),
        video_size: None,
    })
}

/// Extends `image`'s right and bottom edge texels out to `extended`.
///
/// Block alignment can only round the surface's extent *up*, so when an
/// image ends mid-block the last block holds transparent padding and the
/// whole surface has to be encoded alpha-aware. Repeating the edge texel
/// across that sliver keeps it opaque. The sliver is at most
/// `TEXTURE_BLOCK_SIDE - 1` texels wide on each axis.
#[cfg(test)]
fn replicate_edges_into(canvas: &mut RgbaImage, image: URect, extended: UVec2) {
    for y in image.min.y..extended.y.min(canvas.height()) {
        let source_y = y.min(image.max.y - 1);
        for x in image.min.x..extended.x.min(canvas.width()) {
            if x < image.max.x && y < image.max.y {
                continue;
            }
            let source_x = x.min(image.max.x - 1);
            let texel = *canvas.get_pixel(source_x, source_y);
            canvas.put_pixel(x, y, texel);
        }
    }
}

pub fn video_decode_side(max_texture_side: u32) -> u32 {
    if max_texture_side == 0 {
        1024
    } else {
        max_texture_side
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_rgba_to_square_pads_mismatched_aspect_with_transparency() {
        // 8x3 on a 8px square: the image is 3 rows tall, so row 3 is inside
        // the aligned block and gets the edge repeated into it, while rows
        // 4-7 are true padding and stay transparent.
        let source = RgbaImage::from_pixel(8, 3, Rgba([10, 20, 30, 255]));

        let decoded = fit_rgba_to_square(source, 0).expect("image should fit");

        assert_eq!(decoded.side, 8);
        assert_eq!(decoded.rgba.len(), 8 * 8 * 4);
        let opaque = decoded
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] == 255)
            .count();
        // 8x3 image plus the 8x1 replicated alignment row.
        assert_eq!(opaque, 8 * 4, "image rows plus the block-alignment row");
        let transparent = decoded
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] == 0)
            .count();
        assert_eq!(transparent, 8 * 4, "the remaining rows stay padding");
    }

    /// Edge replication exists only to fill a block-alignment sliver. It must
    /// never spill further than that, or a small image would be smeared
    /// across its own margin instead of being letterboxed.
    #[test]
    fn edge_replication_never_exceeds_one_block() {
        for (width, height) in [(4031u32, 2887u32), (999, 501), (2, 1), (1000, 1000)] {
            let decoded = padded_gradient(width, height);
            let content = decoded.content;
            let image_width = width.min(decoded.side);
            let image_height = height.min(decoded.side);
            assert!(
                content.width() - image_width < TEXTURE_BLOCK_SIDE,
                "{width}x{height}: replicated {} columns",
                content.width() - image_width
            );
            assert!(
                content.height() - image_height < TEXTURE_BLOCK_SIDE,
                "{width}x{height}: replicated {} rows",
                content.height() - image_height
            );
        }
    }

    #[test]
    fn fit_rgba_to_square_scales_to_maximum_side() {
        let source = RgbaImage::from_pixel(4, 2, Rgba([10, 20, 30, 255]));

        let decoded = fit_rgba_to_square(source, 2).expect("image should fit");

        // Requested 2px, block-aligned up to 4px; the image is still scaled
        // to the 2px limit, so alignment costs margin and not detail.
        assert_eq!(decoded.side, 4);
        assert_eq!(decoded.rgba.len(), 4 * 4 * 4);
    }

    /// Deterministic seeded dimension generator for geometry/byte-accounting
    /// property tests, avoiding redundant multi-megapixel BC7 encodes while
    /// exercising every block-alignment residue and aspect ratio.
    fn seeded_dimensions(seed: u64, count: usize, max_side: u32) -> Vec<(u32, u32)> {
        let mut state = seed;
        let mut next_side = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            1 + ((state >> 32) as u32 % max_side)
        };
        (0..count).map(|_| (next_side(), next_side())).collect()
    }

    #[test]
    fn a_square_side_is_always_encodable_as_blocks() {
        // Pin edge cases across every mod-4 residue and odd/power-of-2
        // boundaries, plus a deterministic seeded sample.
        let mut sides = vec![1u32, 2, 3, 4, 5, 215, 511, 1023];
        sides.extend(
            seeded_dimensions(0xA116_0001, 16, 512)
                .into_iter()
                .map(|(w, _)| w),
        );
        for source_side in sides {
            let source = RgbaImage::from_pixel(source_side, source_side, Rgba([9, 9, 9, 255]));
            let decoded = fit_rgba_to_square(source, 0).expect("image should fit");
            assert_eq!(
                decoded.side % TEXTURE_BLOCK_SIDE,
                0,
                "side {} produced unaligned square {}",
                source_side,
                decoded.side
            );
            assert!(decoded.side >= source_side, "alignment never shrinks");
            assert!(
                decoded.side - source_side < TEXTURE_BLOCK_SIDE,
                "alignment adds less than one block of padding"
            );
        }
    }

    #[test]
    fn bc7_surfaces_are_a_quarter_the_size_and_visually_lossless() {
        // A gradient rather than a flat fill: a constant image compresses
        // perfectly in any format and would prove nothing about quality.
        let mut source = RgbaImage::new(64, 64);
        for (x, y, pixel) in source.enumerate_pixels_mut() {
            *pixel = Rgba([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8, 255]);
        }
        let decoded = fit_rgba_to_square(source.clone(), 0).expect("image should fit");

        let rgba = encode_billboard_surface(&decoded, BillboardTextureFormat::Rgba8);
        let bc7 = encode_billboard_surface(&decoded, BillboardTextureFormat::Bc7);
        let rgba_surface = rgba.surface.expect("a surface");
        let bc7_surface = bc7.surface.as_ref().expect("a surface");
        assert_eq!(rgba_surface.mip_level_count, hero_mip_level_count(64, 64));
        assert_eq!(bc7_surface.mip_level_count, hero_mip_level_count(64, 64));
        assert_eq!(
            rgba_surface.pixels.len(),
            BillboardTextureFormat::Rgba8.surface_bytes(64, 64)
        );
        assert_eq!(
            bc7_surface.pixels.len(),
            BillboardTextureFormat::Bc7.surface_bytes(64, 64)
        );
        assert_eq!(
            BillboardTextureFormat::Bc7.mip_level_bytes(64, 64) * 4,
            BillboardTextureFormat::Rgba8.mip_level_bytes(64, 64),
            "BC7 mip 0 is one byte per texel"
        );

        // Decode the blocks back and measure real error, so a change that
        // silently produced garbage blocks of the right length still fails.
        let surface = bc7.surface.as_ref().expect("a surface");
        let mut restored = vec![0u8; (surface.width * surface.height * 4) as usize];
        let blocks_x = (surface.width / TEXTURE_BLOCK_SIDE) as usize;
        for block_y in 0..(surface.height / TEXTURE_BLOCK_SIDE) as usize {
            for block_x in 0..blocks_x {
                let block = &surface.pixels[(block_y * blocks_x + block_x) * 16..][..16];
                let mut texels = [0u8; 64];
                bcdec_rs::bc7(block, &mut texels, 16);
                for row in 0..4 {
                    let start = ((block_y * 4 + row) * surface.width as usize + block_x * 4) * 4;
                    restored[start..start + 16].copy_from_slice(&texels[row * 16..row * 16 + 16]);
                }
            }
        }
        let squared_error: f64 = decoded
            .rgba
            .iter()
            .zip(restored.iter())
            .map(|(source, restored)| {
                let error = f64::from(source.abs_diff(*restored));
                error * error
            })
            .sum();
        let mse = squared_error / decoded.rgba.len() as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(f64::EPSILON)).log10();
        assert!(psnr > 40.0, "BC7 round trip only reached {psnr:.1} dB");
    }

    /// Builds a `width` x `height` opaque gradient centred on a transparent
    /// square, the way a real catalog image arrives.
    fn padded_gradient(width: u32, height: u32) -> DecodedImage {
        let mut source = RgbaImage::new(width, height);
        for (x, y, pixel) in source.enumerate_pixels_mut() {
            *pixel = Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255]);
        }
        fit_rgba_to_square(source, 0).expect("image should fit")
    }

    #[test]
    fn alpha_classification_finds_a_source_image_s_own_transparency() {
        assert_eq!(
            classify_surface_alpha(&[7, 7, 7, 255]),
            SurfaceAlpha::Opaque
        );
        assert_eq!(classify_surface_alpha(&[0, 0, 0, 0]), SurfaceAlpha::Mixed);
        assert_eq!(
            classify_surface_alpha(&[7, 7, 7, 255, 0, 0, 0, 0]),
            SurfaceAlpha::Mixed
        );
        // A soft edge is neither fully on nor fully off, and must not be
        // encoded as opaque — that would erase it.
        assert_eq!(classify_surface_alpha(&[7, 7, 7, 128]), SurfaceAlpha::Mixed);
    }

    /// The surface must cover every image pixel and no padding at all.
    ///
    /// Missing part of the content would render the billboard with a hole in
    /// it; including padding would put transparency in the surface and force
    /// the 5.2x slower alpha-aware BC7 preset.
    #[test]
    fn the_surface_covers_the_image_and_nothing_but_the_image() {
        let mut cases = vec![
            (260u32, 390u32),
            (128, 384),
            (300, 195),
            (250, 250),
            (431, 287),
            (64, 512),
            (1, 1),
            (5, 7),
        ];
        cases.extend(seeded_dimensions(0xC0DE_0002, 12, 384));
        for (width, height) in cases {
            let decoded = padded_gradient(width, height);
            let encoded = encode_billboard_surface(&decoded, BillboardTextureFormat::Bc7);
            let surface = encoded.surface.as_ref().expect("a surface");
            let content = decoded.content;

            let rect = URect::new(
                surface.x,
                surface.y,
                surface.x + surface.width,
                surface.y + surface.height,
            );
            assert_eq!(
                rect, content,
                "{width}x{height}: surface {rect:?} does not match content {content:?}"
            );
            assert!(
                rect.max.x <= decoded.side && rect.max.y <= decoded.side,
                "{width}x{height}: surface left the canvas"
            );
        }
    }

    /// Cropping to the image is the whole point of the content rectangle: no
    /// surface should contain padding, so none should need the 5.2x slower
    /// alpha-aware preset.
    ///
    /// This holds even for sides that are not multiples of 4 (41% of the
    /// catalog) because `fit_rgba_to_square` replicates the image's own edge
    /// texels across the block-alignment sliver.
    #[test]
    fn cropping_to_the_image_leaves_the_surface_opaque() {
        let mut cases = vec![
            (260u32, 390u32),
            (128, 384),
            (300, 195),
            (64, 512),
            (431, 287),
            (1, 1),
            (5, 7),
            (13, 3),
        ];
        cases.extend(seeded_dimensions(0xC0DE_0003, 12, 384));
        for (width, height) in cases {
            let decoded = padded_gradient(width, height);
            let encoded = encode_billboard_surface(&decoded, BillboardTextureFormat::Bc7);
            assert_eq!(
                encoded.encode_tally.mixed_surfaces, 0,
                "{width}x{height} needed the alpha-aware preset"
            );
            assert_eq!(encoded.encode_tally.opaque_surfaces, 1);
        }
    }

    /// A source image that carries its own transparency must keep it. The
    /// crop excludes the padding, so this is the only way alpha can reach a
    /// surface — and encoding it opaque would erase it.
    #[test]
    fn a_transparent_source_image_still_encodes_alpha_aware() {
        let mut source = RgbaImage::new(64, 64);
        for (x, y, pixel) in source.enumerate_pixels_mut() {
            let alpha = if x < 32 { 255 } else { 0 };
            *pixel = Rgba([(x * 4) as u8, (y * 4) as u8, 0, alpha]);
        }
        let decoded = fit_rgba_to_square(source, 0).expect("image should fit");
        let encoded = encode_billboard_surface(&decoded, BillboardTextureFormat::Bc7);
        assert_eq!(encoded.encode_tally.mixed_surfaces, 1);
        assert_eq!(encoded.encode_tally.opaque_surfaces, 0);
    }

    /// Block alignment has to grow the surface *outward* from the image.
    /// Growing inward would silently crop a strip of pixels off every edge.
    #[test]
    fn the_surface_is_block_aligned_without_cropping_image_pixels() {
        // 431x287 (and seeded odd/non-multiple-of-4 pairs): both sides are off
        // a 4px block boundary so the centred image starts and ends mid-block
        // before `fit_rgba_to_square` snaps and extends it.
        let mut cases = vec![(431u32, 287u32), (1, 1), (3, 5), (215, 137)];
        cases.extend(seeded_dimensions(0xC0DE_0004, 12, 384));
        for (width, height) in cases {
            let decoded = padded_gradient(width, height);
            let encoded = encode_billboard_surface(&decoded, BillboardTextureFormat::Bc7);
            let surface = encoded.surface.as_ref().expect("a surface");

            assert_eq!(surface.x % TEXTURE_BLOCK_SIDE, 0, "unaligned origin");
            assert_eq!(surface.y % TEXTURE_BLOCK_SIDE, 0, "unaligned origin");
            assert_eq!(surface.width % TEXTURE_BLOCK_SIDE, 0, "unaligned width");
            assert_eq!(surface.height % TEXTURE_BLOCK_SIDE, 0, "unaligned height");
            assert!(
                surface.width >= width && surface.height >= height,
                "{width}x{height}: alignment cropped image pixels"
            );
            assert!(
                surface.width - width < TEXTURE_BLOCK_SIDE
                    && surface.height - height < TEXTURE_BLOCK_SIDE,
                "{width}x{height}: alignment grew by more than one block"
            );
        }
    }

    /// The VRAM budget charges a point before its decode starts, using
    /// `billboard_surface_bytes`. If that estimate and the encoder disagree,
    /// the budget either overshoots VRAM or leaves part of it permanently
    /// unusable — so they are pinned to each other here across the aspect
    /// ratios that dominate the catalog (2:3 and 3:4 portrait, 3:2
    /// landscape, and square) plus a seeded sample of non-block-aligned sizes.
    #[test]
    fn the_vram_estimate_matches_what_encoding_actually_produces() {
        // One catalog-sized picture: small ones never reach the size limits.
        let mut cases = vec![
            (4031u32, 2887u32),
            (128, 192),
            (192, 256),
            (300, 200),
            (256, 256),
            (64, 384),
            (250, 250),
            (431, 287),
            (1, 1),
            (5, 7),
        ];
        cases.extend(seeded_dimensions(0xC0DE_0005, 12, 384));
        for (width, height) in cases {
            let decoded = padded_gradient(width, height);
            for format in [BillboardTextureFormat::Bc7, BillboardTextureFormat::Rgba8] {
                let encoded = encode_billboard_surface(&decoded, format);
                let actual = encoded.surface.expect("a surface").pixels.len();
                let estimated = billboard_surface_bytes(UVec2::new(width, height), format);
                assert_eq!(
                    estimated, actual,
                    "{width}x{height} {format:?}: estimate {estimated} != actual {actual}"
                );
            }
        }
    }

    #[test]
    fn video_timing_plays_native_rates_up_to_the_cap() {
        let native = VideoTiming::new(Some(24.0), DEFAULT_MAX_VIDEO_FPS);
        assert_eq!(native.fps(), 24.0);

        let capped = VideoTiming::new(Some(120.0), DEFAULT_MAX_VIDEO_FPS);
        assert_eq!(capped.fps(), DEFAULT_MAX_VIDEO_FPS);

        let unknown = VideoTiming::new(None, 30.0);
        assert_eq!(unknown.fps(), 30.0);
    }

    #[test]
    fn video_time_maps_to_stable_frame_indices() {
        let timing = VideoTiming::new(Some(30.0), DEFAULT_MAX_VIDEO_FPS);
        assert_eq!(timing.frame_index(0.0), 0);
        assert_eq!(timing.frame_index(0.05), 1);
    }

    #[test]
    fn filter_paths_survive_both_unescaping_levels() {
        assert_eq!(
            filter_graph_path(Path::new(r"E:\Shows\A [1].mkv")),
            r"'E\:\\Shows\\A [1].mkv'"
        );
        // The quote steps outside the graph-level quotes; the option level
        // then unescapes `\'`.
        assert_eq!(
            filter_graph_path(Path::new("Frieren's Journey.mkv")),
            r"'Frieren\'\''s Journey.mkv'"
        );
    }

    #[test]
    fn subtitles_are_drawn_on_the_file_clock_less_their_delay() {
        let timing = VideoTiming::new(Some(10.0), DEFAULT_MAX_VIDEO_FPS);
        let source = VideoSource {
            location: MediaLocation::File(PathBuf::from("a.mkv")),
            video_stream_index: Some(0),
            subtitles: Some(SubtitleBurn {
                track_kind_index: 2,
                delay_seconds: 0.5,
                file_start_seconds: 0.25,
            }),
        };
        let arguments: Vec<String> = video_stream_arguments(&source, timing, 40, None, None)
            .into_iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert!(arguments.windows(2).any(|pair| pair == ["-map", "0:0"]));
        assert!(arguments
            .windows(2)
            .any(|pair| pair == ["-filter_threads", "4"]));
        assert!(arguments
            .windows(2)
            .any(|pair| pair == crate::video_frame::passthrough_args()));
        let filters = &arguments[arguments.iter().position(|a| a == "-vf").expect("filters") + 1];
        assert!(filters.starts_with(
            "fps=10,setpts=PTS+3.750000/TB,subtitles=filename='a.mkv':si=2,setpts=PTS-3.750000/TB,"
        ));
    }

    use crate::ffmpeg_pipe::test_support::TempDirGuard;

    fn write_test_png(path: &Path, rgba: [u8; 4]) {
        let image = RgbaImage::from_pixel(4, 4, Rgba(rgba));
        image.save(path).expect("write test png");
    }

    #[test]
    fn open_image_file_reads_regular_png_and_rejects_directories_and_oversized_files() {
        let dir = TempDirGuard::new("spatial_viewer_open_image_regular");
        let png_path = dir.path().join("ok.png");
        write_test_png(&png_path, [12, 34, 56, 255]);

        let decoded = open_image_file(&png_path).expect("regular PNG decodes");
        assert_eq!(decoded.dimensions(), (4, 4));
        assert_eq!(decoded.get_pixel(0, 0).0, [12, 34, 56, 255]);

        assert!(
            open_image_file(dir.path()).is_err(),
            "directories must be rejected as non-regular files"
        );

        let empty_path = dir.path().join("empty.png");
        File::create(&empty_path).expect("create empty file");
        assert!(open_image_file(&empty_path).is_err());

        let oversized_path = dir.path().join("oversized.png");
        let oversized = File::create(&oversized_path).expect("create sparse file");
        oversized
            .set_len(MAX_IMAGE_FILE_BYTES + 1)
            .expect("set sparse length");
        drop(oversized);
        let error = open_image_file(&oversized_path).expect_err("oversized file rejected");
        assert!(
            error.to_string().contains("exceeds"),
            "unexpected error: {error:#}"
        );
    }

    /// A GIF whose first frame is smaller than its canvas and has a hole.
    fn write_test_gif(path: &Path) {
        const PALETTE: [u8; 9] = [200, 10, 20, 0, 0, 0, 30, 40, 250];
        let mut encoder =
            gif::Encoder::new(File::create(path).unwrap(), 5, 4, &PALETTE).expect("gif header");
        for (left, buffer) in [(1, vec![0, 1, 2, 0, 1, 2]), (0, vec![2; 6])] {
            encoder
                .write_frame(&gif::Frame {
                    left,
                    top: 1,
                    width: 3,
                    height: 2,
                    transparent: Some(1),
                    dispose: gif::DisposalMethod::Previous,
                    buffer: buffer.into(),
                    ..Default::default()
                })
                .expect("gif frame");
        }
    }

    #[test]
    fn a_gif_shows_its_first_frame_in_its_place_on_the_canvas() {
        let dir = TempDirGuard::new("spatial_viewer_open_gif");
        let path = dir.path().join("moving.gif");
        write_test_gif(&path);
        let image = open_image_dynamic(&path).expect("GIF decodes").into_rgba8();
        assert_eq!(image.dimensions(), (5, 4));
        let (red, blue) = ([200, 10, 20, 255], [30, 40, 250, 255]);
        for (x, y, pixel) in image.enumerate_pixels() {
            match (x, y) {
                (1, 1 | 2) => assert_eq!(pixel.0, red, "{x},{y}"),
                (3, 1 | 2) => assert_eq!(pixel.0, blue, "{x},{y}"),
                // Around the frame, and through the hole in it.
                _ => assert_eq!(pixel.0[3], 0, "{x},{y}"),
            }
        }
    }

    #[test]
    fn a_broken_gif_is_an_error() {
        let dir = TempDirGuard::new("spatial_viewer_broken_gif");
        let path = dir.path().join("moving.gif");
        write_test_gif(&path);
        let whole = std::fs::read(&path).unwrap();
        let first_frame = 13 + 4 * 3 + 8 + 10;
        let mut no_size = whole.clone();
        no_size[6..10].fill(0);
        // The first frame claims more pixels than any image may have.
        let mut huge_frame = whole.clone();
        let descriptor = 13 + 4 * 3 + 8;
        assert_eq!(huge_frame[descriptor], b',');
        huge_frame[descriptor + 5..descriptor + 9].fill(0xff);
        for (name, bytes) in [
            ("header", &whole[..10]),
            ("no frame", &whole[..13 + 4 * 3]),
            ("cut in the frame", &whole[..first_frame + 2]),
            ("no size", &no_size),
            ("huge frame", &huge_frame),
        ] {
            std::fs::write(&path, bytes).unwrap();
            let error = open_image_dynamic(&path).expect_err(name);
            assert!(
                error.chain().any(|cause| cause.is::<ImageError>()),
                "{name}: {error:#}"
            );
        }
    }

    /// Moves and sizes the first frame of [`write_test_gif`]'s picture.
    fn place_first_frame(gif: &mut [u8], left: u16, width: u16) {
        let descriptor = 13 + 4 * 3 + 8;
        assert_eq!(gif[descriptor], b',');
        gif[descriptor + 1..descriptor + 3].copy_from_slice(&left.to_le_bytes());
        gif[descriptor + 5..descriptor + 7].copy_from_slice(&width.to_le_bytes());
    }

    #[test]
    fn a_gif_whose_first_frame_misses_its_canvas_is_an_error() {
        let dir = TempDirGuard::new("spatial_viewer_missing_gif");
        let path = dir.path().join("moving.gif");
        write_test_gif(&path);
        let mut gif = std::fs::read(&path).unwrap();
        for (left, width) in [(5, 3), (900, 3), (1, 0)] {
            place_first_frame(&mut gif, left, width);
            std::fs::write(&path, &gif).unwrap();
            let error = open_image_dynamic(&path).expect_err("nothing of it shows");
            assert!(error.chain().any(|cause| cause.is::<ImageError>()));
        }
        // One that only sticks out is cut off there, as browsers do.
        place_first_frame(&mut gif, 4, 3);
        std::fs::write(&path, &gif).unwrap();
        let image = open_image_dynamic(&path).unwrap().into_rgba8();
        assert_eq!(image.dimensions(), (5, 4));
        assert_eq!(image.get_pixel(4, 1).0, [200, 10, 20, 255]);
        assert_eq!(image.get_pixel(3, 1).0[3], 0);
    }

    #[cfg(unix)]
    #[test]
    fn open_image_file_rejects_symlinks_devices_and_fifos_without_blocking() {
        use std::os::unix::fs::symlink;

        let dir = TempDirGuard::new("spatial_viewer_open_image_unix");
        let real_png = dir.path().join("real.png");
        write_test_png(&real_png, [200, 100, 50, 255]);

        let link_png = dir.path().join("link.png");
        symlink(&real_png, &link_png).expect("create symlink");
        assert!(
            open_image_file(&link_png).is_err(),
            "symlink leaf must be rejected via O_NOFOLLOW"
        );

        // A FIFO with no writer would block forever without O_NONBLOCK.
        let fifo_path = dir.path().join("hang.png");
        let status = Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let fifo_clone = fifo_path.clone();
        let error = crate::ffmpeg_pipe::test_support::run_with_watchdog(
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            "open_image_file on FIFO",
            move || open_image_file(&fifo_clone),
        )
        .expect_err("FIFO must be rejected");
        assert!(
            error.to_string().contains("non-regular"),
            "unexpected FIFO error: {error:#}"
        );

        // Character device must also be rejected immediately without reading.
        assert!(
            crate::ffmpeg_pipe::test_support::run_with_watchdog(
                crate::test_fixtures::TEST_HANG_TIMEOUT,
                "open_image_file on /dev/zero",
                || open_image_file(Path::new("/dev/zero")),
            )
            .is_err(),
            "/dev/zero must be rejected"
        );
    }

    #[test]
    fn windows_device_path_guard_blocks_mixed_slashes_nt_global_and_dos_devices() {
        for bad in [
            r"\\.\PhysicalDrive0",
            r"//./pipe/test",
            r"\\./pipe/test",
            r"//.\pipe\test",
            r"\\?\pipe\foo",
            r"//?/pipe/foo",
            r"\\?\global\pipe\foo",
            r"\\?\globalroot\device\harddisk0\partition0",
            r"C:\tmp\CON.png",
            r"C:/tmp/nul .png",
            r"C:\tmp\AUX",
            r"C:\tmp\PRN.jpg",
            r"C:\tmp\COM1.webp",
            r"C:\tmp\LPT9:stream",
            r"C:\tmp\CONIN$.png",
            r"C:\tmp\conout$.png",
            r"C:\CON\image.png",
        ] {
            assert!(
                is_windows_device_path_str(bad),
                "device path must be rejected: {bad}"
            );
        }
        for ok in [
            r"C:\tmp\console.png",
            r"C:\tmp\com10.png",
            r"C:\tmp\lpt0.png",
            r"C:\tmp\null_image.png",
            r"\\?\C:\Users\demo\pic.png",
        ] {
            assert!(
                !is_windows_device_path_str(ok),
                "regular path must be accepted: {ok}"
            );
        }
    }

    #[test]
    fn base_tile_mip_layout_partitions_exact_byte_counts() {
        for (bc1, expected_total) in [(true, BASE_TILE_BC1_BYTES), (false, BASE_TILE_RGBA8_BYTES)] {
            let mut cursor = 0usize;
            for mip in 0..BASE_TILE_MIP_LEVELS {
                let (offset, len) = base_tile_mip_byte_range(mip, bc1);
                assert_eq!(offset, cursor, "mip {mip} (bc1={bc1}) gap/overlap");
                assert!(len > 0);
                cursor += len;
            }
            assert_eq!(cursor, expected_total);
        }
        assert_eq!(base_tile_mip_side(0), 128);
        assert_eq!(base_tile_mip_side(BASE_TILE_MIP_LEVELS - 1), 4);
    }

    #[test]
    fn base_tile_bc1_round_trips_gradient_with_high_psnr() {
        let mut src = RgbaImage::new(256, 384);
        for (x, y, pixel) in src.enumerate_pixels_mut() {
            *pixel = Rgba([
                x as u8,
                ((y * 255) / 383) as u8,
                (((x + y) * 255) / 639) as u8,
                255,
            ]);
        }
        let tile = encode_base_tile_from_rgba(src.as_raw(), 256, 384, UVec2::new(256, 384), true);
        assert!(tile.bc1);
        assert!(!tile.has_alpha);
        assert_eq!(tile.mips.len(), BASE_TILE_BC1_BYTES);
        assert_eq!(tile.source_size, UVec2::new(256, 384));

        // Compare mip 0 BC1 round-trip against the RGBA reference.
        let ref_rgba = resample_to_base_tile_rgba(src.as_raw(), 256, 384);
        let (mip0_off, mip0_len) = base_tile_mip_byte_range(0, true);
        let mip0_blocks = &tile.mips[mip0_off..mip0_off + mip0_len];
        let mut restored = vec![0u8; (BASE_TILE_SIDE * BASE_TILE_SIDE * 4) as usize];
        let blocks_x = (BASE_TILE_SIDE / 4) as usize;
        for by in 0..blocks_x {
            for bx in 0..blocks_x {
                let block = &mip0_blocks[(by * blocks_x + bx) * 8..][..8];
                let mut texels = [0u8; 64];
                bcdec_rs::bc1(block, &mut texels, 16);
                for row in 0..4 {
                    let start = ((by * 4 + row) * BASE_TILE_SIDE as usize + bx * 4) * 4;
                    restored[start..start + 16].copy_from_slice(&texels[row * 16..row * 16 + 16]);
                }
            }
        }
        let sq_err: f64 = ref_rgba
            .iter()
            .zip(restored.iter())
            .map(|(a, b)| {
                let d = f64::from(a.abs_diff(*b));
                d * d
            })
            .sum();
        let mse = sq_err / ref_rgba.len() as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(f64::EPSILON)).log10();
        assert!(
            psnr > 32.0,
            "BC1 base tile round trip only reached {psnr:.1} dB"
        );
    }

    #[test]
    fn base_tile_bc1_preserves_punchthrough_cutout_alpha() {
        let mut src = RgbaImage::new(128, 128);
        for (x, _y, pixel) in src.enumerate_pixels_mut() {
            if x < 64 {
                *pixel = Rgba([220, 80, 40, 255]);
            } else {
                *pixel = Rgba([0, 0, 0, 0]);
            }
        }
        let tile = encode_base_tile_from_rgba(src.as_raw(), 128, 128, UVec2::new(128, 128), true);
        assert!(tile.has_alpha);

        let (mip0_off, mip0_len) = base_tile_mip_byte_range(0, true);
        let mip0_blocks = &tile.mips[mip0_off..mip0_off + mip0_len];
        let mut restored = vec![0u8; (BASE_TILE_SIDE * BASE_TILE_SIDE * 4) as usize];
        let blocks_x = (BASE_TILE_SIDE / 4) as usize;
        for by in 0..blocks_x {
            for bx in 0..blocks_x {
                let block = &mip0_blocks[(by * blocks_x + bx) * 8..][..8];
                let mut texels = [0u8; 64];
                bcdec_rs::bc1(block, &mut texels, 16);
                for row in 0..4 {
                    let start = ((by * 4 + row) * BASE_TILE_SIDE as usize + bx * 4) * 4;
                    restored[start..start + 16].copy_from_slice(&texels[row * 16..row * 16 + 16]);
                }
            }
        }
        for y in 0..128usize {
            for x in 0..128usize {
                let alpha = restored[(y * 128 + x) * 4 + 3];
                if x < 64 {
                    assert_eq!(alpha, 255, "opaque pixel ({x}, {y}) lost alpha");
                } else {
                    assert_eq!(alpha, 0, "transparent pixel ({x}, {y}) became opaque");
                }
            }
        }
    }

    #[test]
    fn encode_still_billboard_surface_matches_surface_bytes_and_piggybacks_base_tile() {
        for (width, height) in [(300u32, 450u32), (403, 287), (256, 256), (99, 51)] {
            let mut src = RgbaImage::new(width, height);
            for (x, y, pixel) in src.enumerate_pixels_mut() {
                *pixel = Rgba([(x % 256) as u8, (y % 256) as u8, 120, 255]);
            }
            let (encoded, base_tile) =
                encode_still_billboard_surface(src, 0, BillboardTextureFormat::Bc7, Some(true))
                    .expect("still encode succeeds");
            let surface = encoded.surface.expect("surface produced");
            assert_eq!(
                surface.pixels.len(),
                billboard_surface_bytes(UVec2::new(width, height), BillboardTextureFormat::Bc7),
                "{width}x{height} still encode byte length must match VRAM budget estimate"
            );
            assert_eq!(encoded.encode_tally.opaque_surfaces, 1);
            assert_eq!(encoded.encode_tally.mixed_surfaces, 0);
            let tile = base_tile.expect("piggybacked base tile");
            assert_eq!(tile.source_size, UVec2::new(width, height));
            assert_eq!(tile.mips.len(), BASE_TILE_BC1_BYTES);
            assert!(!tile.has_alpha);
        }
    }

    #[test]
    fn striped_rgb8_bc7_matches_rgba8_encode_bit_for_bit() {
        // Non-block-aligned dimensions spanning multiple 64-row strips verify
        // edge-pixel clamping and strip-boundary alignment match the RGBA path.
        for (width, height) in [(131u32, 195u32), (256, 130), (77, 133)] {
            let mut rgb = image::RgbImage::new(width, height);
            let mut rgba = RgbaImage::new(width, height);
            for y in 0..height {
                for x in 0..width {
                    let r = ((x * 7 + y * 3) % 256) as u8;
                    let g = ((x * 5 + y * 11) % 256) as u8;
                    let b = ((x * 13 + y * 2) % 256) as u8;
                    rgb.put_pixel(x, y, image::Rgb([r, g, b]));
                    rgba.put_pixel(x, y, Rgba([r, g, b, 255]));
                }
            }
            let (dyn_encoded, dyn_tile) = encode_still_billboard_surface_dynamic(
                image::DynamicImage::ImageRgb8(rgb),
                0,
                BillboardTextureFormat::Bc7,
                Some(true),
            )
            .expect("dynamic RGB8 encode succeeds");
            let (rgba_encoded, rgba_tile) =
                encode_still_billboard_surface(rgba, 0, BillboardTextureFormat::Bc7, Some(true))
                    .expect("RGBA8 encode succeeds");
            let dyn_surf = dyn_encoded.surface.expect("dynamic surface");
            let rgba_surf = rgba_encoded.surface.expect("rgba surface");
            assert_eq!(
                (dyn_surf.x, dyn_surf.y, dyn_surf.width, dyn_surf.height),
                (rgba_surf.x, rgba_surf.y, rgba_surf.width, rgba_surf.height),
                "{width}x{height} surface geometry must match"
            );
            assert_eq!(
                dyn_surf.pixels, rgba_surf.pixels,
                "{width}x{height} striped RGB8->BC7 blocks must be bit-identical to RGBA8->BC7"
            );
            let dt = dyn_tile.expect("dynamic base tile");
            let rt = rgba_tile.expect("rgba base tile");
            assert_eq!(dt.source_size, rt.source_size);
            assert_eq!(dt.has_alpha, rt.has_alpha);
            assert_eq!(dt.mips.len(), rt.mips.len());
            assert_eq!(dt.mips, rt.mips);
        }
    }

    #[test]
    fn srgb_linear_lut_round_trips_every_u8_bit_exactly() {
        let srgb_to_lin = &*SRGB_TO_LINEAR_U16;
        let lin_to_srgb = &*LINEAR_U14_TO_SRGB;
        for v in 0u8..=255 {
            let lin = u64::from(srgb_to_lin[v as usize]);
            assert_eq!(
                linear_u16_to_srgb(lin, lin_to_srgb),
                v,
                "sRGB {v} did not round-trip bit-exactly via linear LUT"
            );
        }
        // Physical linear midpoint of 0 and 255 is sRGB 188 (0.5^(1/2.4)), not 128.
        let mid_lin = (u64::from(srgb_to_lin[0]) + u64::from(srgb_to_lin[255])).div_ceil(2);
        assert_eq!(linear_u16_to_srgb(mid_lin, lin_to_srgb), 188);
    }

    #[test]
    fn base_tile_and_capped_hero_preserve_linear_checkerboard_luminance() {
        // 1px black/white checkerboard (256x256): physical linear mean is 0.5 -> sRGB 188.
        let mut rgb = RgbImage::new(256, 256);
        let mut rgba = RgbaImage::new(256, 256);
        for y in 0..256 {
            for x in 0..256 {
                let v = if (x ^ y) & 1 == 0 { 255u8 } else { 0u8 };
                rgb.put_pixel(x, y, image::Rgb([v, v, v]));
                rgba.put_pixel(x, y, Rgba([v, v, v, 255]));
            }
        }
        // Base tile (downsample 256 -> 128 + mip chain down to 4x4)
        let tile_rgb =
            encode_base_tile_from_rgb(rgb.as_raw(), 256, 256, UVec2::new(256, 256), false);
        let tile_rgba =
            encode_base_tile_from_rgba(rgba.as_raw(), 256, 256, UVec2::new(256, 256), false);
        assert_eq!(tile_rgb.mips, tile_rgba.mips);
        for (ch, &val) in tile_rgb.avg_rgba.iter().enumerate().take(3) {
            assert!(
                val.abs_diff(188) <= 1,
                "base tile linear average channel {ch} was {val}, expected ~188"
            );
        }

        // Capped Hero (<2x shrink via the shared filter: 256 -> 192)
        let (capped_rgb, _) = encode_still_billboard_surface_dynamic(
            DynamicImage::ImageRgb8(rgb.clone()),
            192,
            BillboardTextureFormat::Bc7,
            None,
        )
        .expect("capped rgb encode");
        let (capped_rgba, _) =
            encode_still_billboard_surface(rgba.clone(), 192, BillboardTextureFormat::Bc7, None)
                .expect("capped rgba encode");
        let sr = capped_rgb.surface.expect("rgb surface");
        let sa = capped_rgba.surface.expect("rgba surface");
        assert_eq!(
            sr.pixels, sa.pixels,
            "capped linear resize RGB8 vs RGBA8 must be bit-identical"
        );
        // Decode mip 2 (48x48) from BC7 and check linear-light average (~188, not 128).
        let mip0_len = BillboardTextureFormat::Bc7.mip_level_bytes(sr.width, sr.height);
        let mip1_len = BillboardTextureFormat::Bc7.mip_level_bytes(sr.width >> 1, sr.height >> 1);
        let mip2_block = &sr.pixels[mip0_len + mip1_len..mip0_len + mip1_len + 16];
        let mut texels = [0u8; 64];
        bcdec_rs::bc7(mip2_block, &mut texels, 16);
        let mean_r: u32 = texels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| u32::from(p[0]))
            .sum::<u32>()
            / 16;
        assert!(
            mean_r.abs_diff(188) <= 4,
            "capped hero mip2 linear average was {mean_r}, expected ~188"
        );
    }

    #[test]
    fn hero_mip_chain_matches_wgpu_layout_and_preserves_linear_luminance() {
        for (width, height) in [(131u32, 195u32), (403, 287), (64, 64), (16, 4)] {
            let mut src = RgbaImage::new(width, height);
            for (x, y, pixel) in src.enumerate_pixels_mut() {
                let v = if (x ^ y) & 1 == 0 { 255u8 } else { 0u8 };
                *pixel = Rgba([v, v, v, 255]);
            }
            for format in [BillboardTextureFormat::Rgba8, BillboardTextureFormat::Bc7] {
                let (encoded, _) = encode_still_billboard_surface(src.clone(), 0, format, None)
                    .expect("hero encode");
                let surface = encoded.surface.expect("surface");
                let expected_mips = hero_mip_level_count(surface.width, surface.height);
                assert_eq!(surface.mip_level_count, expected_mips);
                assert_eq!(
                    surface.pixels.len(),
                    format.surface_bytes(surface.width, surface.height)
                );

                // Verify wgpu Image descriptor & trilinear anisotropic sampler.
                let mip_count = surface.mip_level_count;
                let w = surface.width;
                let h = surface.height;
                let pixels = surface.pixels.clone();
                let bevy_img = billboard_surface_to_bevy_image(surface);
                assert_eq!(bevy_img.texture_descriptor.mip_level_count, mip_count);
                match bevy_img.sampler {
                    ImageSampler::Descriptor(desc) => {
                        assert_eq!(desc.mag_filter, ImageFilterMode::Linear);
                        assert_eq!(desc.min_filter, ImageFilterMode::Linear);
                        assert_eq!(desc.mipmap_filter, ImageFilterMode::Linear);
                        assert_eq!(desc.anisotropy_clamp, 16);
                    }
                    other => panic!("expected explicit trilinear sampler, got {other:?}"),
                }

                // Walk to the final 1x1 mip and confirm linear luminance (~188).
                let mut offset = 0usize;
                for mip in 0..mip_count - 1 {
                    let mw = (w >> mip).max(1);
                    let mh = (h >> mip).max(1);
                    offset += format.mip_level_bytes(mw, mh);
                }
                let last_slice = &pixels[offset..];
                let last_r = match format {
                    BillboardTextureFormat::Rgba8 => {
                        assert_eq!(last_slice.len(), 4);
                        last_slice[0]
                    }
                    BillboardTextureFormat::Bc7 => {
                        assert_eq!(last_slice.len(), 16);
                        let mut texels = [0u8; 64];
                        bcdec_rs::bc7(last_slice, &mut texels, 16);
                        texels[0]
                    }
                };
                assert!(
                    last_r.abs_diff(188) <= 3,
                    "{width}x{height} {format:?} 1x1 mip was {last_r}, expected ~188"
                );
            }
        }
    }

    #[test]
    fn bc1_ramp_cpu_decode_matches_rgb565_quantization() {
        // Confirms CPU intel_tex_2::bc1 + bcdec_rs::bc1 reproduces the exact
        // RGB565 bit-replication bias observed on GPU for flat gray blocks
        // (inherent to BC1's 5-6-5 endpoint format, not a GPU decode mismatch).
        let ramp = [0u8, 32, 64, 96, 128, 160, 192, 224, 255];
        let mut decoded_rgb = Vec::new();
        for v in ramp {
            let rgba = [v, v, v, 255].repeat(16);
            let surface = RgbaSurface {
                width: 4,
                height: 4,
                stride: 16,
                data: &rgba,
            };
            let block = bc1::compress_blocks(&surface);
            let mut out = [0u8; 64];
            bcdec_rs::bc1(&block, &mut out, 16);
            decoded_rgb.push((v, [out[0], out[1], out[2]]));
        }
        // Exact RGB565 quantization emitted by intel_tex_2::bc1 and decoded
        // identically by bcdec_rs::bc1 on CPU and Vulkan GPU hardware.
        assert_eq!(
            decoded_rgb,
            vec![
                (0, [0, 0, 0]),
                (32, [33, 32, 33]),
                (64, [66, 65, 66]),
                (96, [99, 97, 99]),
                (128, [132, 130, 132]),
                (160, [156, 162, 156]),
                (192, [189, 190, 189]),
                (224, [222, 223, 222]),
                (255, [255, 255, 255]),
            ]
        );
    }

    #[test]
    fn unaligned_square_normalizes_for_bc7_full_mip_layout() {
        let raw_rgba = vec![180u8; 66 * 66 * 4];
        let decoded = DecodedImage::full(66, raw_rgba);

        let encoded = encode_billboard_surface(&decoded, BillboardTextureFormat::Bc7);
        let surface = encoded.surface.expect("aligned BC7 surface");

        assert_eq!(encoded.side, 68);
        assert_eq!(surface.x, 0);
        assert_eq!(surface.y, 0);
        assert_eq!(surface.width, 68);
        assert_eq!(surface.height, 68);
        assert_eq!(surface.width % TEXTURE_BLOCK_SIDE, 0);
        assert_eq!(surface.height % TEXTURE_BLOCK_SIDE, 0);
        assert_eq!(
            surface.mip_level_count,
            hero_mip_level_count(surface.width, surface.height)
        );
        assert_eq!(
            surface.pixels.len(),
            BillboardTextureFormat::Bc7.surface_bytes(surface.width, surface.height)
        );
    }

    #[test]
    fn odd_mips_preserve_transparent_edges_and_match_opaque_rgb() {
        let rgb = [255, 255, 0, 0, 0].map(|v| [v; 3]);
        let rgba = rgb.map(|[r, g, b]| [r, g, b, 255]);
        let map = resize_rgba_linear(rgba.as_flattened(), 5, 1, 2, 1);
        assert_eq!(
            resize_rgb_linear(rgb.as_flattened(), 5, 1, 2, 1),
            [map[0], map[1], map[2], map[4], map[5], map[6]]
        );
        let cutout = rgb.map(|[r, _, _]| [r, 0, 255 - r, r]);
        let filtered = resize_rgba_linear(cutout.as_flattened(), 5, 1, 2, 1);
        assert!(filtered[3] > filtered[7] && filtered[3] < 255);
        for pixel in filtered.chunks_exact(4).filter(|p| p[3] > 0) {
            assert_eq!(pixel[..3], [255, 0, 0]);
        }
    }

    #[test]
    fn video_poster_and_tiles_use_the_displayed_rectangle_even_with_alpha() {
        for size in [UVec2::new(1920, 1080), UVec2::new(1080, 1920)] {
            let output = video_extent(size, 512);
            let mut decoded =
                DecodedImage::video(output, [200, 120, 60, 255].repeat(512 * 288), 512);
            decoded.video_size = Some(size);
            let hero = encode_billboard_surface(&decoded, BillboardTextureFormat::Rgba8)
                .surface
                .unwrap();
            assert_eq!((hero.width, hero.height), (output.x, output.y));
            assert_eq!(
                (hero.x, hero.y),
                ((512 - output.x) / 2, (512 - output.y) / 2)
            );
            let base = encode_base_tile_from_decoded(&decoded, Some(size.yx()), false).unwrap();
            let mid = encode_mid_tile_from_decoded(&decoded, None, false).unwrap();
            assert_eq!((base.source_size, mid.source_size), (size, size));
            assert!(!base.has_alpha && !mid.has_alpha);
            assert_eq!(base.avg_rgba, [200, 120, 60, 255]);
            assert_eq!(mid.avg_rgba, base.avg_rgba);
            decoded.rgba.fill(0);
            assert_eq!(
                atlas_content_geometry(&decoded, None),
                (decoded.content, size)
            );
            assert!(
                encode_mid_tile_from_decoded(&decoded, None, false)
                    .unwrap()
                    .has_alpha
            );
        }
    }

    #[test]
    fn video_stills_probe_once_per_file_revision_and_retry_failures() {
        let dir = TempDirGuard::new("poster_probe");
        let path = dir.path().join("clip");
        std::fs::write(&path, b"a").unwrap();
        assert_eq!(poster_chroma(&path, || bail!("temporary failure")), None);
        assert_eq!(poster_chroma(&path, || Ok(None)), None);
        assert_eq!(poster_chroma(&path, || panic!("duplicate probe")), None);
        std::fs::write(&path, b"new clip").unwrap();
        let rotated = Some([256, 128]);
        assert_eq!(poster_chroma(&path, || Ok(rotated)), rotated);
        assert_eq!(poster_chroma(&path, || panic!("duplicate probe")), rotated);
    }

    #[test]
    fn video_cpu_fallback_matches_serial_resampling_through_the_last_mip() {
        let size = UVec2::new(641, 361);
        let rgba = (0..size.x * size.y * 4)
            .map(|i| (i.wrapping_mul(0x9e3779b9) >> 24) as u8)
            .collect::<Vec<_>>();
        let image = DecodedImage::video(size, rgba.clone(), 513);
        let (pixels, levels) = video_mips(image.rgba, image.content.size());
        let mut expected = rgba;
        let mut source = size;
        let mut output = image.content.size();
        let mut rest = pixels.as_slice();
        for _ in 0..levels {
            expected = spatial_api::resample::downsample_rgba8_linear_antiring(
                &expected, source.x, source.y, output.x, output.y,
            );
            assert!(rest.starts_with(&expected));
            rest = &rest[expected.len()..];
            source = output;
            output = (output / 2).max(UVec2::ONE);
        }
        assert!(rest.is_empty());
        assert_eq!(source, UVec2::ONE);
    }

    #[test]
    fn video_extent_respects_odd_device_caps_and_thin_frames() {
        for (size, expected) in [
            ((1, 16384), (1, 513)),
            ((16384, 1), (513, 1)),
            ((641, 359), (513, 287)),
            ((21, 9), (21, 9)),
        ] {
            assert_eq!(video_extent(size.into(), 513), UVec2::from(expected));
        }
    }

    #[test]
    fn skinny_striped_still_matches_linear_luminance_between_base_and_mid() {
        // 1536x256 repeating [0, 255, 0] vertical stripes -> exact 1/3 linear
        // luminance (sRGB ~156). Mid upsamples Y (256 -> 512) while X downsamples
        // 1536 -> 512 (3:1), so X must suppress frequencies above Nyquist.
        let w = 1536u32;
        let h = 256u32;
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if x % 3 == 1 { 255u8 } else { 0u8 };
                let p3 = ((y * w + x) * 3) as usize;
                rgb[p3] = v;
                rgb[p3 + 1] = v;
                rgb[p3 + 2] = v;
                let p4 = ((y * w + x) * 4) as usize;
                rgba[p4] = v;
                rgba[p4 + 1] = v;
                rgba[p4 + 2] = v;
                rgba[p4 + 3] = 255;
            }
        }
        let base_rgb = encode_base_tile_from_rgb(&rgb, w, h, UVec2::new(w, h), false);
        let mid_rgb = encode_mid_tile_from_rgb(&rgb, w, h, UVec2::new(w, h), false);
        let base_rgba = encode_base_tile_from_rgba(&rgba, w, h, UVec2::new(w, h), false);
        let mid_rgba = encode_mid_tile_from_rgba(&rgba, w, h, UVec2::new(w, h), false);

        assert!(
            base_rgb.avg_rgba[0].abs_diff(mid_rgb.avg_rgba[0]) <= 1,
            "skinny RGB Base ({}) vs Mid ({}) luminance diverged",
            base_rgb.avg_rgba[0],
            mid_rgb.avg_rgba[0]
        );
        assert!(
            base_rgba.avg_rgba[0].abs_diff(mid_rgba.avg_rgba[0]) <= 1,
            "skinny RGBA Base ({}) vs Mid ({}) luminance diverged",
            base_rgba.avg_rgba[0],
            mid_rgba.avg_rgba[0]
        );
        // Linear 1/3 -> sRGB ~156 (NOT 255 from aliased center-column sampling!).
        assert!(
            mid_rgb.avg_rgba[0].abs_diff(156) <= 2,
            "expected ~156 sRGB for 1/3 linear luminance, got {}",
            mid_rgb.avg_rgba[0]
        );
    }

    #[test]
    fn all_tile_mips_match_the_shared_antiring_filter() {
        let src = RgbaImage::from_fn(511, 193, |x, y| {
            Rgba([(x ^ y) as u8, x as u8, y as u8, 255])
        });
        let tile = encode_base_tile_from_rgba(src.as_raw(), 511, 193, UVec2::new(511, 193), false);
        let mut reference = src.into_raw();
        let (mut w, mut h) = (511, 193);
        for mip in 0..BASE_TILE_MIP_LEVELS {
            let side = base_tile_mip_side(mip);
            reference = spatial_api::resample::downsample_rgba8_linear_antiring(
                &reference, w, h, side, side,
            );
            let (start, len) = base_tile_mip_byte_range(mip, false);
            assert_eq!(&tile.mips[start..start + len], reference);
            (w, h) = (side, side);
        }
    }

    #[test]
    fn mid_mip2_base_piggyback_matches_direct_base_and_guards_mixed_alpha_and_small_axes() {
        // 1. Opaque 1024x1024 -> uses Mid mip 2 shortcut, matches direct Base luminance within 1 LSB.
        let mut opaque = RgbImage::new(1024, 1024);
        for (x, y, px) in opaque.enumerate_pixels_mut() {
            let checker = ((x / 4 + y / 4) % 2) as u8 * 255;
            *px = image::Rgb([checker, (x % 256) as u8, (y % 256) as u8]);
        }
        let dyn_opaque = DynamicImage::ImageRgb8(opaque);
        let (mid_opt, base_via_mid) =
            encode_mid_and_optional_base_tile_from_dynamic(&dyn_opaque, false, Some(false));
        let direct_base = encode_base_tile_from_dynamic(&dyn_opaque, false).unwrap();
        let base_via_mid = base_via_mid.expect("opaque >=512 piggyback base");
        assert!(mid_opt.is_some());
        assert!(!base_via_mid.has_alpha);
        for c in 0..3 {
            assert!(
                base_via_mid.avg_rgba[c].abs_diff(direct_base.avg_rgba[c]) <= 1,
                "channel {c} luminance mismatch: {} vs {}",
                base_via_mid.avg_rgba[c],
                direct_base.avg_rgba[c]
            );
        }

        // 2. Mixed-alpha 1024x1024 with thin alpha=12 cutout (< BASE_TILE_ALPHA_CUTOFF = 13):
        // MUST fall back to direct area resampling so alpha cutout parity is exact!
        let mut mixed = RgbaImage::from_pixel(1024, 1024, Rgba([220, 140, 80, 255]));
        for y in 0..16 {
            for x in 0..16 {
                mixed.put_pixel(x, y, Rgba([220, 140, 80, 0]));
            }
        }
        let dyn_mixed = DynamicImage::ImageRgba8(mixed);
        let (_, base_mixed_via_mid) =
            encode_mid_and_optional_base_tile_from_dynamic(&dyn_mixed, false, Some(false));
        let direct_mixed_base = encode_base_tile_from_dynamic(&dyn_mixed, false).unwrap();
        let base_mixed_via_mid = base_mixed_via_mid.expect("mixed piggyback base");
        assert_eq!(base_mixed_via_mid.has_alpha, direct_mixed_base.has_alpha);
        assert_eq!(base_mixed_via_mid.mips, direct_mixed_base.mips);

        // 3. Skinny 1024x256 (one axis < 512): MUST NOT reuse Mid mip 2 (direct Base exact).
        let skinny = DynamicImage::ImageRgb8(RgbImage::from_fn(1024, 256, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        }));
        let (_, base_skinny_via_mid) =
            encode_mid_and_optional_base_tile_from_dynamic(&skinny, false, Some(false));
        let direct_skinny_base = encode_base_tile_from_dynamic(&skinny, false).unwrap();
        assert_eq!(base_skinny_via_mid.unwrap().mips, direct_skinny_base.mips);

        // 4. 1024x1024 RGBA with a SINGLE alpha=254 texel: averaging 2x2 to 512x512
        // rounds (254 + 255 + 255 + 255 + 2) / 4 = 255 (opaque in mip0!), so checking
        // opacity on mip0 would falsely take the Mid mip 2 shortcut! Because opacity
        // is checked on the ORIGINAL source, Base must take the direct path (bit-exact
        // against `encode_base_tile_from_dynamic`) rather than Mid's linear mip 2.
        let mut subtle_alpha = RgbaImage::from_fn(1024, 1024, |x, y| {
            // High-frequency checkerboard so linear-light mip 2 differs from
            // direct sRGB area box resampling, proving which path ran.
            let v = if ((x ^ y) & 1) == 0 { 255 } else { 0 };
            Rgba([v, 0, 255 - v, 255])
        });
        subtle_alpha.put_pixel(0, 0, Rgba([255, 0, 0, 254]));
        // Confirm mip0 truly rounds to opaque (proving the trap this test guards).
        let mip0_check = resample_to_tile_rgba(subtle_alpha.as_raw(), 1024, 1024, MID_TILE_SIDE);
        assert_eq!(classify_surface_alpha(&mip0_check), SurfaceAlpha::Opaque);

        let dyn_subtle = DynamicImage::ImageRgba8(subtle_alpha);
        let (_, base_subtle_via_mid) =
            encode_mid_and_optional_base_tile_from_dynamic(&dyn_subtle, false, Some(false));
        let direct_subtle_base = encode_base_tile_from_dynamic(&dyn_subtle, false).unwrap();
        let base_subtle_via_mid = base_subtle_via_mid.expect("subtle alpha piggyback base");
        assert_eq!(
            base_subtle_via_mid.mips, direct_subtle_base.mips,
            "1024x1024 with single alpha=254 texel must NOT take opaque-only Mid mip 2 shortcut"
        );

        // 5. Cancellation between Mid and Base skips Base encode cleanly.
        let cancel_calls = std::cell::Cell::new(0u32);
        let (mid_c, base_c) = encode_mid_and_optional_base_tile_from_dynamic_cancellable(
            &dyn_subtle,
            false,
            Some(false),
            || {
                let n = cancel_calls.get();
                cancel_calls.set(n + 1);
                // Cancel once Mid mip loop finishes (right before Base encode).
                n >= MID_TILE_MIP_LEVELS + 3
            },
        );
        assert!(mid_c.is_some());
        assert!(
            base_c.is_none(),
            "cancellation between Mid and Base must skip Base encoding"
        );

        // 6. Decoded video frames (potentially pre-scaled by FFmpeg) must NEVER
        // take the opaque-only Mid mip 2 shortcut — Base must match direct encode bit-for-bit.
        let mut vid_rgba = vec![0u8; 512 * 512 * 4];
        for y in 0..512u32 {
            for x in 0..512u32 {
                let idx = ((y * 512 + x) * 4) as usize;
                let v = if ((x / 2 + y / 2) & 1) == 0 { 250 } else { 15 };
                vid_rgba[idx..idx + 4].copy_from_slice(&[v, (x % 256) as u8, (y % 256) as u8, 255]);
            }
        }
        let decoded_vid = DecodedImage::full(512, vid_rgba);
        let (mid_vid, base_vid) = encode_mid_and_optional_base_tile_from_decoded(
            &decoded_vid,
            Some(UVec2::new(512, 512)),
            false,
            Some(false),
        );
        let direct_vid_base =
            encode_base_tile_from_decoded(&decoded_vid, Some(UVec2::new(512, 512)), false).unwrap();
        assert!(mid_vid.is_some());
        assert_eq!(
            base_vid.expect("video piggyback base").mips,
            direct_vid_base.mips,
            "decoded video stills must always use direct Base resampling"
        );
    }

    #[test]
    fn hero_mip_piggyback_captures_unpadded_opaque_and_guards_padded_and_skinny_sources() {
        // 1. Clean unpadded 2048x2048 opaque RGB -> captures unpadded Hero mip and drops DynamicImage!
        let big = DynamicImage::ImageRgb8(RgbImage::from_fn(2048, 2048, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        }));
        let (_, base_opt, captured_mid, fallback_src) =
            encode_still_billboard_surface_with_piggybacks(
                big,
                2048,
                BillboardTextureFormat::Bc7,
                Some(false),
                true,
            )
            .unwrap();
        assert!(base_opt.is_some());
        assert!(
            captured_mid.is_some(),
            "unpadded 2048x2048 opaque Hero must capture intermediate mip for Mid"
        );
        assert!(
            fallback_src.is_none(),
            "full-resolution DynamicImage must be dropped once Hero mip is captured"
        );
        let mid_tile = encode_mid_tile_from_captured_mip(captured_mid.as_ref().unwrap(), false);
        assert_eq!(mid_tile.source_size, UVec2::new(2048, 2048));

        // 2. Non-multiple-of-4 (1026x1026) has BC7 edge padding -> MUST NOT capture padded Hero mip!
        let padded =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(1026, 1026, image::Rgb([10, 20, 30])));
        let (_, base_opt, captured_mid, fallback_src) =
            encode_still_billboard_surface_with_piggybacks(
                padded,
                2048,
                BillboardTextureFormat::Bc7,
                Some(false),
                true,
            )
            .unwrap();
        assert!(base_opt.is_some());
        assert!(
            captured_mid.is_none(),
            "padded BC7 surface must never feed Hero mip to Mid"
        );
        assert!(
            fallback_src.is_some(),
            "padded BC7 surface must keep original DynamicImage for Mid"
        );

        // 3. Extreme aspect ratio 4096x256 (height < 512) -> mip 1 is 2048x128 (< min(256, 512) = 256!),
        // so MUST NOT shrink height below 256 before Mid!
        let skinny =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(4096, 256, image::Rgb([40, 80, 120])));
        let (_, base_opt, captured_mid, fallback_src) =
            encode_still_billboard_surface_with_piggybacks(
                skinny,
                4096,
                BillboardTextureFormat::Bc7,
                Some(false),
                true,
            )
            .unwrap();
        assert!(base_opt.is_some());
        assert!(
            captured_mid.is_none(),
            "4096x256 must not undersample height below 256 for Mid"
        );
        assert!(fallback_src.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_hanging_stand_in_times_out_and_cleans_up() {
        use crate::ffmpeg_pipe::test_support::{
            describe_process_state, is_process_gone, read_recorded_pids, run_with_watchdog,
            wait_until_process_gone, write_script, PidFileCleanupGuard,
        };

        let dir = TempDirGuard::new("spatial_viewer_video_still_hang");
        let pid_file = dir.path().join("pids.txt");
        let _cleanup = PidFileCleanupGuard(pid_file.clone());
        let script = dir.path().join("fake_ffmpeg.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nsleep 300 &\nchild=$!\nprintf '%s\\n%s\\n' \"$$\" \"$child\" > \"{tmp}\" && mv \"{tmp}\" \"{dst}\"\nwait\n",
                tmp = dir.path().join("pids.tmp").display(),
                dst = pid_file.display(),
            ),
        );
        let fake_video = dir.path().join("hang.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let timeout = Duration::from_millis(750);
        let started = Instant::now();
        let script_clone = script.clone();
        let video_clone = fake_video.clone();
        let error = run_with_watchdog(
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            "decode_video_still hanging stand-in",
            move || {
                decode_video_still_with(script_clone.as_os_str(), timeout, &video_clone, 1.0, 64)
            },
        )
        .expect_err("hanging stand-in must return an error");
        let elapsed = started.elapsed();

        assert!(
            error.downcast_ref::<CommandTimedOut>().is_some(),
            "expected CommandTimedOut, got: {error:#}"
        );
        let top_message = error.to_string();
        assert!(
            top_message.contains("hang.mp4") && top_message.contains("0.8s"),
            "outermost error message must name file and timeout, got: {top_message}"
        );
        assert!(
            elapsed >= timeout * 2 / 3,
            "returned too early ({elapsed:?}) for timeout {timeout:?}"
        );

        let pids = read_recorded_pids(&pid_file);
        assert_eq!(
            pids.len(),
            2,
            "expected parent and background child PIDs in {}",
            pid_file.display()
        );
        assert!(
            is_process_gone(pids[0]),
            "direct stand-in process was not reaped: {}",
            describe_process_state(pids[0])
        );
        assert!(
            wait_until_process_gone(pids[1], crate::test_fixtures::TEST_HANG_TIMEOUT),
            "background child process was left behind: {}",
            describe_process_state(pids[1])
        );
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_skips_fallback_after_seek_timeout() {
        use crate::ffmpeg_pipe::test_support::{
            assert_single_pid_reaped, run_with_watchdog, write_script, PidFileCleanupGuard,
        };

        let dir = TempDirGuard::new("spatial_viewer_video_still_one_attempt");
        let seek_pid_file = dir.path().join("seek_pid.txt");
        let fallback_pid_file = dir.path().join("fallback_pid.txt");
        let _cleanup_seek = PidFileCleanupGuard(seek_pid_file.clone());
        let _cleanup_fallback = PidFileCleanupGuard(fallback_pid_file.clone());
        let script = dir.path().join("count_and_hang.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-ss\" ]; then\n    printf '%s\\n' \"$$\" > \"{stmp}\" && mv \"{stmp}\" \"{sdst}\"\n    sleep 300\n  fi\ndone\nprintf '%s\\n' \"$$\" > \"{ftmp}\" && mv \"{ftmp}\" \"{fdst}\"\nsleep 300\n",
                stmp = dir.path().join("seek.tmp").display(),
                sdst = seek_pid_file.display(),
                ftmp = dir.path().join("fallback.tmp").display(),
                fdst = fallback_pid_file.display(),
            ),
        );
        let fake_video = dir.path().join("seek_hang.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let timeout = Duration::from_millis(750);
        let script_clone = script.clone();
        let video_clone = fake_video.clone();
        let error = run_with_watchdog(
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            "decode_video_still seek timeout skip",
            move || {
                decode_video_still_with(script_clone.as_os_str(), timeout, &video_clone, 5.0, 64)
            },
        )
        .expect_err("hanging seek must return an error");
        assert!(error.downcast_ref::<CommandTimedOut>().is_some());

        assert!(
            !fallback_pid_file.exists(),
            "timeout on seek must not launch a fallback attempt"
        );
        assert_single_pid_reaped(&seek_pid_file, "seek-timeout skip");
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_shares_budget_across_seek_failure_and_fallback() {
        use crate::ffmpeg_pipe::test_support::{
            assert_single_pid_reaped, run_with_watchdog, write_script, PidFileCleanupGuard,
        };

        let dir = TempDirGuard::new("spatial_viewer_video_still_shared_budget");
        let seek_pid_file = dir.path().join("seek_pid.txt");
        let fallback_pid_file = dir.path().join("fallback_pid.txt");
        let _cleanup_seek = PidFileCleanupGuard(seek_pid_file.clone());
        let _cleanup_fallback = PidFileCleanupGuard(fallback_pid_file.clone());
        // Verify exact shared-deadline propagation deterministically without
        // relying on wall-clock speed.
        let fake_video = dir.path().join("shared_budget.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");
        let timeout = Duration::from_millis(1200);
        let started = Instant::now();
        let mut attempts = Vec::new();
        let injected_error = decode_video_still_attempts(
            &fake_video,
            5.0,
            timeout,
            started,
            |seek_seconds, deadline| {
                attempts.push((seek_seconds, deadline));
                if seek_seconds.is_some() {
                    Err(anyhow::anyhow!("seek failed"))
                } else {
                    Err(anyhow::Error::new(CommandTimedOut))
                }
            },
        )
        .expect_err("hanging fallback must time out within shared budget");
        assert_eq!(
            attempts,
            vec![(Some(5.0), started + timeout), (None, started + timeout)],
            "seek and fallback attempts must share the exact same deadline"
        );
        assert!(injected_error.downcast_ref::<CommandTimedOut>().is_some());
        let injected_msg = injected_error.to_string();
        assert!(
            injected_msg.contains("shared_budget.mp4") && injected_msg.contains("1.2s"),
            "outermost timeout error must name file and full budget, got: {injected_msg}"
        );

        // Also exercise real subprocess fallback timeout + PID reaping without
        // wall-clock upper bounds.
        let script = dir.path().join("seek_fail_then_hang.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-ss\" ]; then\n    printf '%s\\n' \"$$\" > \"{stmp}\" && mv \"{stmp}\" \"{sdst}\"\n    exit 1\n  fi\ndone\nprintf '%s\\n' \"$$\" > \"{ftmp}\" && mv \"{ftmp}\" \"{fdst}\"\nsleep 300\n",
                stmp = dir.path().join("seek.tmp").display(),
                sdst = seek_pid_file.display(),
                ftmp = dir.path().join("fallback.tmp").display(),
                fdst = fallback_pid_file.display(),
            ),
        );

        // A busy machine may take longer than the budget to start the script,
        // which then records nothing: give it more until it has.
        for budget in [300, 3_000, 30_000].map(Duration::from_millis) {
            let (script, video) = (script.clone(), fake_video.clone());
            let error = run_with_watchdog(
                crate::test_fixtures::TEST_HANG_TIMEOUT,
                "decode_video_still shared budget",
                move || decode_video_still_with(script.as_os_str(), budget, &video, 5.0, 64),
            )
            .expect_err("hanging fallback must time out within shared budget");
            assert!(
                error.downcast_ref::<CommandTimedOut>().is_some(),
                "expected CommandTimedOut, got: {error:#}"
            );
            if seek_pid_file.exists() && fallback_pid_file.exists() {
                break;
            }
        }

        assert_single_pid_reaped(&seek_pid_file, "shared-budget seek attempt");
        assert_single_pid_reaped(&fallback_pid_file, "shared-budget fallback attempt");
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_succeeds_from_stand_in() {
        use crate::ffmpeg_pipe::test_support::write_script;

        let dir = TempDirGuard::new("spatial_viewer_video_still_ok");
        let side = video_decode_side(64);
        let frame_bytes = side as usize * side as usize * 4;
        let script = dir.path().join("emit_frame.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf 'P7\nWIDTH 64\nHEIGHT 64\nDEPTH 4\nMAXVAL 255\nENDHDR\nRGBA'\ndd if=/dev/zero bs={} count=1 2>/dev/null\n",
                frame_bytes - 4
            ),
        );
        let fake_video = dir.path().join("ok.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let decoded = decode_video_still_with(
            script.as_os_str(),
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            &fake_video,
            1.0,
            64,
        )
        .expect("stand-in returning one frame must succeed");
        assert_eq!(decoded.side, side);
        assert_eq!(decoded.rgba.len(), frame_bytes);
        assert_eq!(&decoded.rgba[..4], b"RGBA");
        assert_eq!(decoded.video_size, Some(UVec2::splat(64)));
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_falls_back_to_first_frame_on_seek_miss() {
        use crate::ffmpeg_pipe::test_support::write_script;

        let dir = TempDirGuard::new("spatial_viewer_video_still_fallback");
        let side = video_decode_side(64);
        let frame_bytes = side as usize * side as usize * 4;
        let script = dir.path().join("seek_miss.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-ss\" ]; then\n    exit 1\n  fi\ndone\nprintf 'P7\nWIDTH 64\nHEIGHT 64\nDEPTH 4\nMAXVAL 255\nENDHDR\n'\ndd if=/dev/zero bs={frame_bytes} count=1 2>/dev/null\n"
            ),
        );
        let fake_video = dir.path().join("short.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let decoded = decode_video_still_with(
            script.as_os_str(),
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            &fake_video,
            10.0,
            64,
        )
        .expect("seek miss must fall back to first frame");
        assert_eq!(decoded.side, side);
        assert_eq!(decoded.rgba.len(), frame_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_rejects_empty_and_truncated_stdout_on_exit_zero() {
        use crate::ffmpeg_pipe::test_support::write_script;

        let dir = TempDirGuard::new("spatial_viewer_video_still_short");
        let side = video_decode_side(64);
        let frame_bytes = side as usize * side as usize * 4;
        let fake_video = dir.path().join("short_out.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        for (name, bytes) in [("empty.sh", 0usize), ("partial.sh", frame_bytes - 1)] {
            let script = dir.path().join(name);
            let body = if bytes == 0 {
                "#!/bin/sh\nexit 0\n".to_owned()
            } else {
                format!("#!/bin/sh\ndd if=/dev/zero bs={bytes} count=1 2>/dev/null\n")
            };
            write_script(&script, &body);

            let error = decode_video_still_with(
                script.as_os_str(),
                crate::test_fixtures::TEST_HANG_TIMEOUT,
                &fake_video,
                0.0,
                64,
            )
            .expect_err("short stdout must fail");
            assert!(
                error.downcast_ref::<CommandTimedOut>().is_none(),
                "short stdout must not be classified as timeout: {error:#}"
            );
            assert!(
                format!("{error:#}").contains("no frame"),
                "unexpected error for {name}: {error:#}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_bounds_stderr_and_stdout_on_failure() {
        use crate::ffmpeg_pipe::test_support::write_script;

        let dir = TempDirGuard::new("spatial_viewer_video_still_bounded_err");
        let script = dir.path().join("noisy_fail.sh");
        // Write >2 MiB to stderr BEFORE stdout to prove concurrent draining
        // prevents pipe deadlock while the caller waits on stdout.
        write_script(
            &script,
            "#!/bin/sh\nprintf 'STDERR_SENTINEL_PREFIX\\n' >&2\ndd if=/dev/zero bs=65536 count=32 2>/dev/null | tr '\\0' 'e' >&2\ndd if=/dev/zero bs=65536 count=32 2>/dev/null\nexit 1\n",
        );
        let fake_video = dir.path().join("noisy.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let error = decode_video_still_with(
            script.as_os_str(),
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            &fake_video,
            0.0,
            64,
        )
        .expect_err("noisy failure must return Err");
        assert!(
            error.downcast_ref::<CommandTimedOut>().is_none(),
            "noisy failure must not time out: {error:#}"
        );
        let full = format!("{error:#}");
        assert!(
            full.contains("STDERR_SENTINEL_PREFIX"),
            "leading stderr must be preserved, got len={}",
            full.len()
        );
        assert!(
            full.len() <= 16 * 1024 + 1024,
            "error message must stay bounded near 16 KiB, got {} bytes",
            full.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_times_out_on_endless_stdout_and_cleans_up() {
        use crate::ffmpeg_pipe::test_support::{
            assert_single_pid_reaped, run_with_watchdog, write_script, PidFileCleanupGuard,
        };

        let dir = TempDirGuard::new("spatial_viewer_video_still_endless");
        let pid_file = dir.path().join("pids.txt");
        let _cleanup = PidFileCleanupGuard(pid_file.clone());
        let script = dir.path().join("endless_stdout.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"{tmp}\" && mv \"{tmp}\" \"{dst}\"\nexec cat /dev/zero\n",
                tmp = dir.path().join("pids.tmp").display(),
                dst = pid_file.display(),
            ),
        );
        let fake_video = dir.path().join("endless.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let timeout = Duration::from_millis(750);
        let script_clone = script.clone();
        let video_clone = fake_video.clone();
        let error = run_with_watchdog(
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            "decode_video_still endless stdout",
            move || {
                decode_video_still_with(script_clone.as_os_str(), timeout, &video_clone, 0.0, 64)
            },
        )
        .expect_err("endless stdout must time out");
        assert!(error.downcast_ref::<CommandTimedOut>().is_some());
        assert_single_pid_reaped(&pid_file, "endless stdout");
    }

    #[cfg(unix)]
    #[test]
    fn decode_video_still_close_stdout_then_hang_times_out_and_cleans_up() {
        use crate::ffmpeg_pipe::test_support::{
            assert_single_pid_reaped, run_with_watchdog, write_script, PidFileCleanupGuard,
        };

        let dir = TempDirGuard::new("spatial_viewer_video_still_close_stdout");
        let pid_file = dir.path().join("pids.txt");
        let closed_marker = dir.path().join("stdout_closed");
        let _cleanup = PidFileCleanupGuard(pid_file.clone());
        let side = video_decode_side(64);
        let frame_bytes = side as usize * side as usize * 4;
        let script = dir.path().join("frame_then_hang.sh");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"{tmp}\" && mv \"{tmp}\" \"{dst}\"\ndd if=/dev/zero bs={frame_bytes} count=1 2>/dev/null\nexec 1>&-\n: > \"{closed}\"\nsleep 300\n",
                tmp = dir.path().join("pids.tmp").display(),
                dst = pid_file.display(),
                closed = closed_marker.display(),
            ),
        );
        let fake_video = dir.path().join("close_stdout.mp4");
        std::fs::write(&fake_video, b"synthetic").expect("write dummy video");

        let timeout = Duration::from_millis(750);
        let script_clone = script.clone();
        let video_clone = fake_video.clone();
        let error = run_with_watchdog(
            crate::test_fixtures::TEST_HANG_TIMEOUT,
            "decode_video_still close stdout then hang",
            move || {
                decode_video_still_with(script_clone.as_os_str(), timeout, &video_clone, 0.0, 64)
            },
        )
        .expect_err("stand-in hanging after closing stdout must time out");
        assert!(error.downcast_ref::<CommandTimedOut>().is_some());
        assert!(
            closed_marker.exists(),
            "stand-in must have closed stdout before timing out so the post-EOF wait loop ran"
        );
        assert_single_pid_reaped(&pid_file, "close stdout then hang");
    }

    #[test]
    fn large_sub_2x_rgba_downscale_has_bounded_scratch() {
        assert!(
            spatial_api::resample::resample_ring_scratch_bytes(6000, 4000, 3540, 2360) < 16 << 20
        );
    }
}
