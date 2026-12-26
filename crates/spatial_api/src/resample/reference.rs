//! Frozen scalar reference from 805fd40 for differential tests.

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

/// Cached 256-entry 8-bit sRGB to linear-light lookup table.
#[inline]
pub fn srgb_u8_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|i| srgb_f32_to_linear(i as f32 / 255.0)))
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
        spans,
        weights,
        max_span_len,
    }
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
    downsample_rows_linear_antiring_dyn(src_w, src_h, dst_w, dst_h, out, &mut |sy, buf| {
        match read_row(sy, buf) {
            Ok(()) => true,
            Err(e) => {
                err = Some(e);
                false
            }
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Non-generic core of the separable 2-pass Lanczos3 resampler so callers do
/// not monomorphize the pixel loops into unoptimized test binaries.
fn downsample_rows_linear_antiring_dyn(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    out: &mut [u8],
    read_row: &mut dyn FnMut(u32, &mut [[f32; 4]]) -> bool,
) {
    let src_w = src_w.max(1);
    let src_h = src_h.max(1);
    let dst_w = dst_w.max(1);
    let dst_h = dst_h.max(1);
    let dst_w_usize = dst_w as usize;
    let expected_out = dst_w_usize.saturating_mul(dst_h as usize).saturating_mul(4);
    assert_eq!(
        out.len(),
        expected_out,
        "destination RGBA buffer size mismatch: {} != {}",
        out.len(),
        expected_out
    );

    let horiz = build_filter_table(src_w, dst_w);
    let vert = build_filter_table(src_h, dst_h);

    let ring_len = vert.max_span_len + 1;
    let mut ring = vec![[0.0f32; 4]; ring_len * dst_w_usize];
    let mut src_row = vec![[0.0f32; 4]; src_w as usize];
    let mut acc = vec![[0.0f32; 4]; dst_w_usize];
    let mut lo = vec![[f32::INFINITY; 4]; dst_w_usize];
    let mut hi = vec![[f32::NEG_INFINITY; 4]; dst_w_usize];

    let mut loaded_until = 0u32;

    for (dy, v_span) in vert.spans.iter().enumerate() {
        let last_needed = v_span.start + v_span.len - 1;
        while loaded_until <= last_needed {
            if !read_row(loaded_until, &mut src_row) {
                return;
            }
            let slot = (loaded_until as usize) % ring_len;
            let dst_row = &mut ring[slot * dst_w_usize..(slot + 1) * dst_w_usize];
            if src_w == dst_w {
                dst_row.copy_from_slice(&src_row);
            } else {
                for (dx, h_span) in horiz.spans.iter().enumerate() {
                    let h_weights = &horiz.weights
                        [h_span.weight_offset..h_span.weight_offset + h_span.len as usize];
                    let src_slice =
                        &src_row[h_span.start as usize..(h_span.start + h_span.len) as usize];
                    let mut sum = [0.0f32; 4];
                    for (px, &w) in src_slice.iter().zip(h_weights.iter()) {
                        sum[0] += px[0] * w;
                        sum[1] += px[1] * w;
                        sum[2] += px[2] * w;
                        sum[3] += px[3] * w;
                    }
                    let mut min_v = [f32::INFINITY; 4];
                    let mut max_v = [f32::NEG_INFINITY; 4];
                    for px in &src_slice[h_span.main_start as usize..h_span.main_end as usize] {
                        for c in 0..4 {
                            min_v[c] = min_v[c].min(px[c]);
                            max_v[c] = max_v[c].max(px[c]);
                        }
                    }
                    dst_row[dx] = [
                        sum[0].clamp(min_v[0], max_v[0]),
                        sum[1].clamp(min_v[1], max_v[1]),
                        sum[2].clamp(min_v[2], max_v[2]),
                        sum[3].clamp(min_v[3], max_v[3]),
                    ];
                }
            }
            loaded_until += 1;
        }

        acc.fill([0.0f32; 4]);
        lo.fill([f32::INFINITY; 4]);
        hi.fill([f32::NEG_INFINITY; 4]);

        let v_weights =
            &vert.weights[v_span.weight_offset..v_span.weight_offset + v_span.len as usize];
        for (rel, &wy) in v_weights.iter().enumerate() {
            let sy = v_span.start + rel as u32;
            let slot = (sy as usize) % ring_len;
            let row = &ring[slot * dst_w_usize..(slot + 1) * dst_w_usize];
            let in_main = (rel as u32) >= v_span.main_start && (rel as u32) < v_span.main_end;
            if in_main {
                for dx in 0..dst_w_usize {
                    let px = row[dx];
                    let a = &mut acc[dx];
                    let mn = &mut lo[dx];
                    let mx = &mut hi[dx];
                    for c in 0..4 {
                        a[c] += px[c] * wy;
                        mn[c] = mn[c].min(px[c]);
                        mx[c] = mx[c].max(px[c]);
                    }
                }
            } else {
                for dx in 0..dst_w_usize {
                    let px = row[dx];
                    let a = &mut acc[dx];
                    for c in 0..4 {
                        a[c] += px[c] * wy;
                    }
                }
            }
        }

        let out_row = &mut out[dy * dst_w_usize * 4..(dy + 1) * dst_w_usize * 4];
        for dx in 0..dst_w_usize {
            let clamped_a = acc[dx][3].clamp(lo[dx][3], hi[dx][3]).clamp(0.0, 1.0);
            let o = dx * 4;
            if clamped_a > 1e-6 {
                let pr = acc[dx][0].clamp(lo[dx][0], hi[dx][0]);
                let pg = acc[dx][1].clamp(lo[dx][1], hi[dx][1]);
                let pb = acc[dx][2].clamp(lo[dx][2], hi[dx][2]);
                let inv_a = 1.0 / clamped_a;
                out_row[o] = linear_f32_to_srgb_u8(pr * inv_a);
                out_row[o + 1] = linear_f32_to_srgb_u8(pg * inv_a);
                out_row[o + 2] = linear_f32_to_srgb_u8(pb * inv_a);
                out_row[o + 3] = (clamped_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            } else {
                out_row[o..o + 4].fill(0);
            }
        }
    }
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
    downsample_rows_linear_antiring_into(src_w, src_h, dst_w, dst_h, out, |sy, buf| {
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
