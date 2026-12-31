//! High-acuity linear-light image resampling shared by host staging and viewer
//! mipmap generation.
//!
//! Uses a strip-streamed separable 2-pass **Lanczos3** filter operating in
//! IEC 61966-2-1 linear light with premultiplied alpha and local main-lobe
//! min/max anti-ringing (`libplacebo` / `mpv` technique). This preserves full
//! passband sharpness without gamma darkening, invisible-RGB alpha edge bleed,
//! or negative-lobe ringing halos, while keeping scratch memory bounded to a
//! small rolling row ring even on 50 MP source images.

use std::sync::OnceLock;

const LANCZOS_A: f64 = 3.0;

/// Exact IEC 61966-2-1 sRGB `[0, 1]` to linear light `[0, 1]`.
#[inline]
pub fn srgb_f32_to_linear(s: f32) -> f32 {
    let s = s.clamp(0.0, 1.0);
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Exact IEC 61966-2-1 linear light `[0, 1]` to 8-bit sRGB.
#[inline]
pub fn linear_f32_to_srgb_u8(l: f32) -> u8 {
    let l = l.clamp(0.0, 1.0);
    let s = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

// Split the linear range at the exponent and top seven mantissa bits.
// Each bucket covers less than one sRGB code (the largest change is at
// white, ~112 codes per unit times a bucket width of 1/256). Find the
// actual rounding boundary with the original transfer function, so the
// hot loop only needs one table read and a comparison.
struct SrgbEncoder {
    buckets: [(u8, f32); 13 * 128 + 1],
}

impl SrgbEncoder {
    // 2^-13 still rounds to black.
    const BLACK: f32 = 1.0 / 8192.0;
    const FIRST: u32 = Self::BLACK.to_bits() >> 16;

    fn shared() -> &'static Self {
        static ENCODER: OnceLock<SrgbEncoder> = OnceLock::new();
        ENCODER.get_or_init(|| Self {
            buckets: std::array::from_fn(|i| {
                let mut low = (Self::FIRST + i as u32) << 16;
                let mut high = low + 0xffff;
                let base = linear_f32_to_srgb_u8(f32::from_bits(low));
                if linear_f32_to_srgb_u8(f32::from_bits(high)) == base {
                    return (base, f32::INFINITY);
                }
                while low + 1 < high {
                    let mid = (low + high) / 2;
                    if linear_f32_to_srgb_u8(f32::from_bits(mid)) == base {
                        low = mid;
                    } else {
                        high = mid;
                    }
                }
                (base, f32::from_bits(high))
            }),
        })
    }

    #[inline]
    fn encode(&self, linear: f32) -> u8 {
        let value = linear.clamp(Self::BLACK, 1.0);
        let index = (value.to_bits() >> 16) - Self::FIRST;
        let (base, threshold) = self.buckets[index as usize];
        base + u8::from(value >= threshold)
    }
}

/// Cached 256-entry 8-bit sRGB to linear-light lookup table.
#[inline]
pub fn srgb_u8_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|i| srgb_f32_to_linear(i as f32 / 255.0)))
}

/// Computes aspect-preserving dimensions that fit inside `max_side x max_side`
/// without upscaling when the source already fits.
pub fn fit_dimensions_in_cap(src_w: u32, src_h: u32, max_side: u32) -> (u32, u32) {
    let src_w = src_w.max(1);
    let src_h = src_h.max(1);
    let max_side = max_side.max(1);
    if src_w <= max_side && src_h <= max_side {
        return (src_w, src_h);
    }
    let wratio = f64::from(max_side) / f64::from(src_w);
    let hratio = f64::from(max_side) / f64::from(src_h);
    let ratio = wratio.min(hratio);
    let dst_w = (f64::from(src_w) * ratio)
        .round()
        .clamp(1.0, f64::from(max_side)) as u32;
    let dst_h = (f64::from(src_h) * ratio)
        .round()
        .clamp(1.0, f64::from(max_side)) as u32;
    (dst_w, dst_h)
}

#[inline]
fn sinc(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 1e-8 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

#[inline]
fn lanczos3(x: f64) -> f64 {
    let ax = x.abs();
    if ax >= LANCZOS_A {
        0.0
    } else {
        sinc(x) * sinc(x / LANCZOS_A)
    }
}

struct TapSpan {
    /// First source index sampled.
    start: u32,
    /// Number of consecutive source indices sampled (`>= 1`).
    len: u32,
    /// Offset into the shared flattened `weights` array.
    weight_offset: usize,
    /// Contiguous relative range `[main_start, main_end)` within `0..len`
    /// belonging to the positive central main lobe (`|d| <= 1.0`), used as the
    /// local anti-ringing clamp neighborhood.
    main_start: u32,
    main_end: u32,
}

struct FilterTable {
    src_len: u32,
    spans: Vec<TapSpan>,
    weights: Vec<f32>,
    max_span_len: usize,
}

fn build_filter_table(src_len: u32, dst_len: u32) -> FilterTable {
    let src_len = src_len.max(1);
    let dst_len = dst_len.max(1);
    let scale = f64::from(src_len) / f64::from(dst_len);
    let filter_scale = scale.max(1.0);
    let inv_filter_scale = 1.0 / filter_scale;
    let support = LANCZOS_A * filter_scale;

    let mut spans = Vec::with_capacity(dst_len as usize);
    let mut weights = Vec::with_capacity((dst_len as usize) * ((support.ceil() as usize * 2) + 2));
    let mut max_span_len = 1usize;

    for dst_i in 0..dst_len {
        let center = (f64::from(dst_i) + 0.5) * scale - 0.5;
        let i0 = (center - support).floor().max(0.0) as u32;
        let i1 = (center + support)
            .ceil()
            .min(f64::from(src_len - 1))
            .max(f64::from(i0)) as u32;
        let weight_offset = weights.len();
        let mut sum = 0.0f64;
        let mut main_start = u32::MAX;
        let mut main_end = 0u32;

        for src_i in i0..=i1 {
            let d = (f64::from(src_i) - center) * inv_filter_scale;
            let w = lanczos3(d);
            weights.push(w as f32);
            sum += w;
            if d.abs() <= 1.0 && w > 0.0 {
                let rel = src_i - i0;
                if main_start == u32::MAX {
                    main_start = rel;
                }
                main_end = rel + 1;
            }
        }
        let len = i1 - i0 + 1;
        if sum.abs() > 1e-12 {
            let inv_sum = (1.0 / sum) as f32;
            for w in &mut weights[weight_offset..weight_offset + len as usize] {
                *w *= inv_sum;
            }
        } else {
            let nearest = center.round().clamp(f64::from(i0), f64::from(i1)) as u32 - i0;
            for w in &mut weights[weight_offset..weight_offset + len as usize] {
                *w = 0.0;
            }
            weights[weight_offset + nearest as usize] = 1.0;
        }
        if main_start == u32::MAX || main_start >= main_end {
            let nearest = center.round().clamp(f64::from(i0), f64::from(i1)) as u32 - i0;
            main_start = nearest;
            main_end = nearest + 1;
        }
        max_span_len = max_span_len.max(len as usize);
        spans.push(TapSpan {
            start: i0,
            len,
            weight_offset,
            main_start,
            main_end,
        });
    }

    FilterTable {
        src_len,
        spans,
        weights,
        max_span_len,
    }
}

/// Estimates the rolling scratch memory (in bytes) required by
/// [`try_downsample_rows_linear_antiring_into`] (ring buffer + row scratch,
/// excluding the destination RGBA buffer) for `src_w x src_h -> dst_w x dst_h`.
pub fn resample_ring_scratch_bytes(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> u64 {
    let y_scale = (f64::from(src_h.max(1)) / f64::from(dst_h.max(1))).max(1.0);
    let ring_rows = ((2.0 * LANCZOS_A * y_scale).ceil() as u64).saturating_add(4);
    let dst_w = u64::from(dst_w.max(1));
    let src_w = u64::from(src_w.max(1));
    let ring_bytes = ring_rows.saturating_mul(dst_w).saturating_mul(16);
    let row_bufs = src_w
        .saturating_mul(16)
        .saturating_add(dst_w.saturating_mul(48));
    ring_bytes.saturating_add(row_bufs)
}

/// Estimates the rolling scratch + output memory (in bytes) required by
/// [`downsample_rows_linear_antiring`] for `src_w x src_h -> dst_w x dst_h`.
pub fn resample_scratch_bytes(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> u64 {
    let out_bytes = u64::from(dst_w.max(1))
        .saturating_mul(u64::from(dst_h.max(1)))
        .saturating_mul(4);
    resample_ring_scratch_bytes(src_w, src_h, dst_w, dst_h).saturating_add(out_bytes)
}

/// Fallible strip-streamed separable 2-pass linear-light premultiplied-alpha
/// anti-ringed Lanczos3 resampler writing tightly packed 8-bit sRGB RGBA
/// directly into caller-owned `out` (`out.len() == dst_w * dst_h * 4`).
///
/// `read_row(sy, row_buf)` is invoked strictly once per source row in ascending
/// order `0..src_h` and must fill `row_buf[0..src_w]` with linear-light
/// premultiplied `[r * a, g * a, b * a, a]` values in `[0.0, 1.0]`. Returning
/// `Err` aborts immediately without reading remaining rows.
pub fn try_downsample_rows_linear_antiring_into<E, F>(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out: &mut [u8],
    mut read_row: F,
) -> Result<(), E>
where
    F: FnMut(u32, &mut [[f32; 4]]) -> Result<(), E>,
{
    let mut err: Option<E> = None;
    let (horiz, vert) = filters(src_w, src_h, dst_w, dst_h, out.len());
    render_band(
        &horiz,
        &vert,
        0,
        out,
        &mut |sy, buf| match read_row(sy, buf) {
            Ok(()) => true,
            Err(e) => {
                err = Some(e);
                false
            }
        },
    );
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

type Pixel = [f32; 4];

#[inline]
fn accumulate(sum: &mut Pixel, pixel: Pixel, weight: f32) {
    for c in 0..4 {
        sum[c] += pixel[c] * weight;
    }
}

// The row contract guarantees finite samples. Comparisons let LLVM use
// packed min/max without having to preserve NaN handling for every tap.
#[inline]
fn minimum(a: Pixel, b: Pixel) -> Pixel {
    std::array::from_fn(|i| if a[i] < b[i] { a[i] } else { b[i] })
}

#[inline]
fn maximum(a: Pixel, b: Pixel) -> Pixel {
    std::array::from_fn(|i| if a[i] > b[i] { a[i] } else { b[i] })
}

#[inline]
fn horizontal(src: &[Pixel], weights: &[f32], span: &TapSpan) -> Pixel {
    let mut sum = [0.0; 4];
    for (&pixel, &weight) in src.iter().zip(weights) {
        accumulate(&mut sum, pixel, weight);
    }
    clamp_main(src, span, sum)
}

#[inline]
fn clamp_main(src: &[Pixel], span: &TapSpan, sum: Pixel) -> Pixel {
    let main = &src[span.main_start as usize..span.main_end as usize];
    let mut lo = main[0];
    let mut hi = main[0];
    for &pixel in &main[1..] {
        lo = minimum(lo, pixel);
        hi = maximum(hi, pixel);
    }
    maximum(lo, minimum(hi, sum))
}

// Interior 2:1 spans have 14 taps. The two outer weights are zero,
// and the four central samples define the anti-ringing bounds. Keep
// the original addition order even though the weights are symmetric.
#[inline(always)]
fn half(weights: &[f32; 12], sample: impl Fn(usize) -> Pixel) -> Pixel {
    let mut sum = [0.0; 4];
    for (i, &weight) in weights.iter().enumerate() {
        accumulate(&mut sum, sample(i), weight);
    }
    let lo = minimum(minimum(sample(4), sample(5)), minimum(sample(6), sample(7)));
    let hi = maximum(maximum(sample(4), sample(5)), maximum(sample(6), sample(7)));
    maximum(lo, minimum(hi, sum))
}

impl FilterTable {
    fn weights_for(&self, span: &TapSpan) -> &[f32] {
        &self.weights[span.weight_offset..span.weight_offset + span.len as usize]
    }

    fn horizontal_row(&self, src: &[Pixel], dst: &mut [Pixel]) {
        if src.len() == dst.len() {
            dst.copy_from_slice(src);
            return;
        }
        let general = |out: &mut [Pixel], spans: &[TapSpan]| {
            for (pixel, span) in out.iter_mut().zip(spans) {
                let samples = &src[span.start as usize..(span.start + span.len) as usize];
                *pixel = horizontal(samples, self.weights_for(span), span);
            }
        };
        // For integer reductions, only the three pixels at either edge
        // can have clipped support. All interior weights are identical.
        let scale = src.len() / dst.len();
        if !src.len().is_multiple_of(dst.len()) || dst.len() < 7 || (scale != 2 && scale < 8) {
            return general(dst, &self.spans);
        }
        let end = dst.len() - 3;
        general(&mut dst[..3], &self.spans[..3]);
        general(&mut dst[end..], &self.spans[end..]);
        if scale != 2 {
            // Interleave four long sums to hide addition latency, retaining
            // tap order within each output.
            let span = &self.spans[3];
            let weights = self.weights_for(span);
            let tail = 3 + (end - 3) / 4 * 4;
            general(&mut dst[tail..end], &self.spans[tail..end]);
            for (chunk, spans) in dst[3..tail]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(self.spans[3..tail].as_chunks::<4>().0)
            {
                let windows: [_; 4] = std::array::from_fn(|i| {
                    let start = spans[i].start as usize;
                    &src[start..start + weights.len()]
                });
                let mut sums = [[0.; 4]; 4];
                for (i, &weight) in weights.iter().enumerate() {
                    for j in 0..4 {
                        accumulate(&mut sums[j], windows[j][i], weight);
                    }
                }
                for j in 0..4 {
                    chunk[j] = clamp_main(windows[j], span, sums[j]);
                }
            }
            return;
        }
        let weights = self.weights_for(&self.spans[3])[1..13].try_into().unwrap();
        for (pixel, samples) in dst[3..end].iter_mut().zip(src[1..].windows(12).step_by(2)) {
            *pixel = half(weights, |i| samples[i]);
        }
    }
}

#[inline]
fn encode_pixel(encoder: &SrgbEncoder, pixel: Pixel) -> [u8; 4] {
    let [r, g, b, a] = pixel;
    let a = a.clamp(0.0, 1.0);
    if a <= 1e-6 {
        return [0; 4];
    }
    let inv = 1.0 / a;
    [
        encoder.encode(r * inv),
        encoder.encode(g * inv),
        encoder.encode(b * inv),
        (a * 255.0 + 0.5) as u8,
    ]
}

fn filters(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out_len: usize,
) -> (FilterTable, FilterTable) {
    let src_w = src_w.max(1);
    let src_h = src_h.max(1);
    let dst_w = dst_w.max(1);
    let dst_h = dst_h.max(1);
    let dst_w_usize = dst_w as usize;
    let expected_out = dst_w_usize.saturating_mul(dst_h as usize).saturating_mul(4);
    assert_eq!(
        out_len, expected_out,
        "destination RGBA buffer size mismatch: {} != {}",
        out_len, expected_out
    );

    let horiz = build_filter_table(src_w, dst_w);
    let vert = build_filter_table(src_h, dst_h);

    (horiz, vert)
}

/// Bands share the full image's coefficients. Only the rolling buffers are
/// private. Start at the first contributing source row, including overlap
/// with the preceding band, so a band boundary never acts as an image edge.
fn render_band(
    horiz: &FilterTable,
    vert: &FilterTable,
    first: usize,
    out: &mut [u8],
    read_row: &mut dyn FnMut(u32, &mut [Pixel]) -> bool,
) {
    let dst_w_usize = horiz.spans.len();
    let ring_len = vert.max_span_len + 1;
    let mut ring = vec![[0.0f32; 4]; ring_len * dst_w_usize];
    let mut src_row = vec![[0.0f32; 4]; horiz.src_len as usize];
    let mut acc = vec![[0.0f32; 4]; dst_w_usize];
    let mut lo = vec![[f32::INFINITY; 4]; dst_w_usize];
    let mut hi = vec![[f32::NEG_INFINITY; 4]; dst_w_usize];

    let encoder = SrgbEncoder::shared();
    let mut loaded_until = vert.spans[first].start;

    for (v_span, out_row) in vert.spans[first..]
        .iter()
        .zip(out.chunks_exact_mut(dst_w_usize * 4))
    {
        let last_needed = v_span.start + v_span.len - 1;
        while loaded_until <= last_needed {
            if !read_row(loaded_until, &mut src_row) {
                return;
            }
            let slot = (loaded_until as usize) % ring_len;
            let dst_row = &mut ring[slot * dst_w_usize..(slot + 1) * dst_w_usize];
            horiz.horizontal_row(&src_row, dst_row);
            loaded_until += 1;
        }

        let v_weights = vert.weights_for(v_span);
        if vert.src_len as usize == 2 * vert.spans.len() && v_span.len == 14 {
            let weights = v_weights[1..13].try_into().unwrap();
            let rows: [_; 12] = std::array::from_fn(|i| {
                let slot = (v_span.start as usize + 1 + i) % ring_len;
                &ring[slot * dst_w_usize..(slot + 1) * dst_w_usize]
            });
            for (dx, pixel) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let filtered = half(weights, |i| rows[i][dx]);
                pixel.copy_from_slice(&encode_pixel(encoder, filtered));
            }
            continue;
        }
        acc.fill([0.0f32; 4]);
        lo.fill([f32::INFINITY; 4]);
        hi.fill([f32::NEG_INFINITY; 4]);

        for (rel, &wy) in v_weights.iter().enumerate() {
            let sy = v_span.start + rel as u32;
            let slot = (sy as usize) % ring_len;
            let row = &ring[slot * dst_w_usize..(slot + 1) * dst_w_usize];
            let in_main = (rel as u32) >= v_span.main_start && (rel as u32) < v_span.main_end;
            if in_main {
                for dx in 0..dst_w_usize {
                    let px = row[dx];
                    accumulate(&mut acc[dx], px, wy);
                    lo[dx] = minimum(lo[dx], px);
                    hi[dx] = maximum(hi[dx], px);
                }
            } else {
                for (sum, &px) in acc.iter_mut().zip(row) {
                    accumulate(sum, px, wy);
                }
            }
        }
        for (dx, pixel) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&encode_pixel(
                encoder,
                maximum(lo[dx], minimum(hi[dx], acc[dx])),
            ));
        }
    }
}

/// Fallible strip-streamed separable 2-pass linear-light premultiplied-alpha
/// anti-ringed Lanczos3 resampler allocating and returning the destination RGBA
/// buffer (`dst_w * dst_h * 4` bytes).
pub fn try_downsample_rows_linear_antiring<E, F>(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    read_row: F,
) -> Result<Vec<u8>, E>
where
    F: FnMut(u32, &mut [[f32; 4]]) -> Result<(), E>,
{
    let dst_w = dst_w.max(1);
    let dst_h = dst_h.max(1);
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    try_downsample_rows_linear_antiring_into(src_w, src_h, dst_w, dst_h, &mut out, read_row)?;
    Ok(out)
}

/// Strip-streamed separable 2-pass linear-light premultiplied-alpha anti-ringed
/// Lanczos3 resampler writing directly into caller-owned `out`.
pub fn downsample_rows_linear_antiring_into<F>(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out: &mut [u8],
    mut read_row: F,
) where
    F: FnMut(u32, &mut [[f32; 4]]),
{
    match try_downsample_rows_linear_antiring_into::<std::convert::Infallible, _>(
        src_w,
        src_h,
        dst_w,
        dst_h,
        out,
        |sy, buf| {
            read_row(sy, buf);
            Ok(())
        },
    ) {
        Ok(()) => {}
        Err(never) => match never {},
    }
}

/// Strip-streamed separable 2-pass linear-light premultiplied-alpha anti-ringed
/// Lanczos3 resampler.
///
/// `read_row(sy, row_buf)` must fill `row_buf[0..src_w]` with linear-light
/// premultiplied `[r * a, g * a, b * a, a]` values in `[0.0, 1.0]`.
/// Returns tightly packed 8-bit sRGB RGBA (`dst_w * dst_h * 4` bytes).
pub fn downsample_rows_linear_antiring<F>(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    mut read_row: F,
) -> Vec<u8>
where
    F: FnMut(u32, &mut [[f32; 4]]),
{
    match try_downsample_rows_linear_antiring::<std::convert::Infallible, _>(
        src_w,
        src_h,
        dst_w,
        dst_h,
        |sy, buf| {
            read_row(sy, buf);
            Ok(())
        },
    ) {
        Ok(out) => out,
        Err(never) => match never {},
    }
}

/// Resamples a tightly packed 8-bit sRGB RGBA buffer (`src_w * src_h * 4` bytes)
/// directly into caller-owned `out` (`dst_w * dst_h * 4` bytes) using
/// linear-light premultiplied-alpha anti-ringed Lanczos3.
pub fn downsample_rgba8_linear_antiring_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out: &mut [u8],
) {
    downsample_rgba8_linear_antiring_parallel_into(src, src_w, src_h, dst_w, dst_h, out, 1);
}

/// Like [`downsample_rgba8_linear_antiring_into`], using at most `threads`
/// threads including the caller. Zero and one run entirely on the caller.
/// Use this for individual frames when spare cores are available. Each
/// worker needs at most [`resample_ring_scratch_bytes`] of rolling scratch.
/// The filter tables and caller-provided source and output are shared.
pub fn downsample_rgba8_linear_antiring_parallel_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out: &mut [u8],
    threads: usize,
) {
    let expected = (src_w as usize)
        .saturating_mul(src_h as usize)
        .saturating_mul(4);
    assert!(
        src.len() >= expected,
        "source RGBA buffer too small: {} < {}",
        src.len(),
        expected
    );
    if src_w == dst_w && src_h == dst_h {
        assert_eq!(out.len(), expected);
        out.copy_from_slice(&src[..expected]);
        return;
    }
    let lut = srgb_u8_to_linear_lut();
    let stride = src_w as usize * 4;
    let (horiz, vert) = filters(src_w, src_h, dst_w, dst_h, out.len());
    let render = |first: usize, band: &mut [u8]| {
        render_band(&horiz, &vert, first, band, &mut |sy, buf| {
            let row = &src[sy as usize * stride..(sy as usize + 1) * stride];
            for (dst_px, px) in buf.iter_mut().zip(row.as_chunks::<4>().0) {
                let a = f32::from(px[3]) * (1.0 / 255.0);
                *dst_px = [
                    lut[px[0] as usize] * a,
                    lut[px[1] as usize] * a,
                    lut[px[2] as usize] * a,
                    a,
                ];
            }
            true
        });
    };
    // Avoid spending more work on overlapping taps than on short bands.
    let height = vert.spans.len();
    let workers = threads.min(height / 16);
    if workers <= 1 {
        return render(0, out);
    }
    let rows = height.div_ceil(workers);
    let bytes = rows * horiz.spans.len() * 4;
    std::thread::scope(|scope| {
        let (first, rest) = out.split_at_mut(bytes);
        for (i, band) in rest.chunks_mut(bytes).enumerate() {
            let render = &render;
            scope.spawn(move || render((i + 1) * rows, band));
        }
        render(0, first);
    });
}

/// Resamples a tightly packed 8-bit sRGB RGBA buffer (`src_w * src_h * 4` bytes)
/// to `dst_w x dst_h` using linear-light premultiplied-alpha anti-ringed Lanczos3.
pub fn downsample_rgba8_linear_antiring(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let mut out = vec![0u8; (dst_w.max(1) as usize) * (dst_h.max(1) as usize) * 4];
    downsample_rgba8_linear_antiring_into(src, src_w, src_h, dst_w, dst_h, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkerboard_averages_in_linear_light_without_gamma_darkening() {
        let (w, h) = (128u32, 128u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if (x + y) % 2 == 0 { 255 } else { 0 };
                let i = ((y * w + x) * 4) as usize;
                src[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let down = downsample_rgba8_linear_antiring(&src, w, h, 32, 32);
        let center = ((16 * 32 + 16) * 4) as usize;
        let lum = down[center];
        assert!(
            (184..=192).contains(&lum),
            "50/50 B&W checkerboard must average to ~188 sRGB (0.5 linear), got {lum}"
        );
    }

    #[test]
    fn premultiplied_alpha_prevents_invisible_rgb_bleed() {
        for (src_w, dst_w) in [(128u32, 64u32), (400u32, 100u32)] {
            let mut src = vec![0u8; (src_w * src_w * 4) as usize];
            for y in 0..src_w {
                for x in 0..src_w {
                    let i = ((y * src_w + x) * 4) as usize;
                    if x < src_w / 2 {
                        src[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
                    } else {
                        // Fully transparent blue must NEVER bleed into the visible red half.
                        src[i..i + 4].copy_from_slice(&[0, 0, 255, 0]);
                    }
                }
            }
            let down = downsample_rgba8_linear_antiring(&src, src_w, src_w, dst_w, dst_w);
            for px in down.as_chunks::<4>().0 {
                if px[3] > 0 {
                    assert!(
                        px[2] <= 1,
                        "invisible blue leaked into visible edge ({src_w}->{dst_w}): {px:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn antiringing_eliminates_overshoot_halos_on_high_contrast_step_edges() {
        let (w, h) = (256u32, 64u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if x < 128 { 40u8 } else { 220u8 };
                let i = ((y * w + x) * 4) as usize;
                src[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let down = downsample_rgba8_linear_antiring(&src, w, h, 100, 25);
        for px in down.as_chunks::<4>().0 {
            assert!(
                (40..=220).contains(&px[0]),
                "anti-ringed Lanczos3 must never undershoot below 40 or overshoot above 220, got {}",
                px[0]
            );
        }
    }

    #[test]
    fn preserves_fine_stripe_acuity_across_odd_and_large_ratios() {
        // 4px-period stripes at 400x400 downscaled to 199x199 (odd, ~2.01x)
        // must keep high contrast rather than smearing out.
        let (w, h) = (400u32, 64u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if (x / 4) % 2 == 0 { 240 } else { 20 };
                let i = ((y * w + x) * 4) as usize;
                src[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let down = downsample_rgba8_linear_antiring(&src, w, h, 199, 32);
        let row = &down[16 * 199 * 4..17 * 199 * 4];
        let min_v = row.as_chunks::<4>().0.iter().map(|p| p[0]).min().unwrap();
        let max_v = row.as_chunks::<4>().0.iter().map(|p| p[0]).max().unwrap();
        assert!(
            max_v - min_v > 180,
            "fine stripe contrast must stay sharp across odd downscale ratios: min={min_v}, max={max_v}"
        );
    }

    #[test]
    fn identity_dimensions_return_exact_copy() {
        let src = vec![12u8, 34, 56, 255, 200, 150, 100, 128];
        let out = downsample_rgba8_linear_antiring(&src, 2, 1, 2, 1);
        assert_eq!(out, src);
    }
}

#[cfg(test)]
mod comparison;

#[cfg(test)]
mod reference;
