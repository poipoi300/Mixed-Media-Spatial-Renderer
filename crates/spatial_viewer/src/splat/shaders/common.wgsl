// Shared types and sampling math for the stochastic splatting passes.
//
// The sampling functions are ports of the reference CUDA implementation from
// Rijsdijk et al., "Gaussian Point Splatting", ACM ToG 45(4), 2026
// (github.com/JorisAR/gaussian-point-splatting, src/core/random/random.cuh and
// src/core/random/poisson.cuh). The polynomial coefficients are reproduced
// exactly: they are fitted approximations, so a "cleaner" rewrite would change
// the distribution being sampled.

// ---------------------------------------------------------------------------
// 64-bit image buffer layout (reference src/config.h)
// ---------------------------------------------------------------------------
//
// Depth occupies the high bits so that a single atomicMin over the whole u64
// resolves visibility: a smaller depth always compares smaller regardless of
// the colour beneath it. That is the entire reason this renderer needs no
// depth sort.
//
//   bits 63..36  depth      (28 bits, normalized near..far)
//   bits 35..24  tiebreak   (12 bits, random)
//   bits 23..16  red        (8 bits)
//   bits 15..8   green      (8 bits)
//   bits 7..0    blue       (8 bits)
//
// The tiebreak field is what keeps the atomicMin from degenerating into a
// darkest-wins filter. Every gaussian of a camera-facing billboard lies on one
// plane and therefore packs an IDENTICAL depth, so the comparison falls
// through to whatever sits below depth. When that was the colour, the surviving
// sample was the darkest one rather than a representative one -- a still frame
// biased dark, and any motion that perturbed the depths re-rolled it.
//
// Its 12 bits cost nothing: the reference sized the colour channels at 12 bits
// to leave headroom for an additive accumulation variant this renderer does not
// implement, and `pack_color` only ever writes 0..255 into them. Narrowing them
// to the 8 bits actually used frees exactly the space the tiebreak needs, with
// no loss of colour or depth precision.
const DEPTH_BITS: u32 = 28u;
const DEPTH_SHIFT: u32 = 36u;
const DEPTH_MAX: u32 = 268435455u;  // (1 << 28) - 1
/// Billboard tag, so the resolve can tell WHICH image a sample came from.
///
/// The resolve must average only the frontmost surface in a pixel, or a near
/// billboard blends with whatever is behind it wherever it fails to win every
/// pass. Deciding that by a depth THRESHOLD cannot work: a billboard tilted
/// away from the camera spans depth itself -- up to its own 6.6-unit diagonal
/// -- which is more than the 6.0-unit gap to its neighbour. Any threshold wide
/// enough to keep one tilted billboard whole is wide enough to merge it with
/// the next image, and any threshold narrow enough to separate them splits
/// single billboards and throws away their own samples. That split is what
/// fizzled at middle distance.
///
/// Identity has no such tension. These 8 bits hold a hash of the billboard
/// index, so the resolve compares SAMPLES-FROM-THE-SAME-IMAGE rather than
/// samples-at-a-similar-depth. A hash rather than the index itself because
/// `billboard_capacity` is 16384 and needs 14 bits; 8 bits of hash gives a
/// 1-in-256 chance that two OVERLAPPING billboards tag alike, and the only
/// cost of a collision is one pixel resolving the way it always used to.
///
/// It sits directly below the depth field, so the atomicMin still orders by
/// depth first and the tag only participates in exact ties.
const BILLBOARD_TAG_SHIFT: u32 = 28u;
const BILLBOARD_TAG_MAX: u32 = 255u;
/// Random low bits, so gaussians of ONE billboard at one depth still break
/// ties uniformly instead of the minimum colour always winning.
const DEPTH_TIEBREAK_SHIFT: u32 = 24u;
const DEPTH_TIEBREAK_MAX: u32 = 15u;  // (1 << 4) - 1
const COLOR_CHANNEL_MAX: u32 = 255u;

/// Eight-bit tag identifying the billboard a sample came from.
fn billboard_tag(billboard_index: u32) -> u32 {
    return hash32(billboard_index) & BILLBOARD_TAG_MAX;
}

/// Reads the tag back out of a packed pixel.
fn unpack_billboard_tag(value: u64) -> u32 {
    return u32((value >> BILLBOARD_TAG_SHIFT) & u64(BILLBOARD_TAG_MAX));
}

/// Empty pixel: maximum depth, black. Chosen so that any real splat wins the
/// atomicMin, and so the resolve pass can recognise "nothing landed here".
fn empty_pixel() -> u64 {
    return (u64(0xFFFFFFFFu) << 32u) | u64(0xFFFFFFFFu);
}

const PI: f32 = 3.14159265358979323846;
const TWO_PI: f32 = 6.28318530717958647692;

/// Truncation radius in standard deviations (reference GAUSSIAN_TRUNCATION_STD).
const GAUSSIAN_TRUNCATION_STD: f32 = 3.0;

/// Below this the sample cannot change an 8-bit output channel, so it is
/// rejected before touching memory.
const MIN_ALPHA: f32 = 0.00392156862745098;  // 1/255

/// One gaussian as stored on disk: nine f16 values, 18 bytes.
///
/// WGSL storage buffers cannot express a 9 x f16 record directly, so the
/// buffer is bound as `array<u32>` and records are unpacked by hand. An 18-byte
/// stride is not 4-byte aligned, so every second record starts mid-word; the
/// unpack below handles both phases rather than assuming alignment.
struct Gaussian {
    mean: vec2<f32>,
    /// Standard deviation along each local axis, as a fraction of the source
    /// image's longer side.
    scale: vec2<f32>,
    rotation: f32,
    color: vec3<f32>,
    opacity: f32,
}

/// Reads gaussian `index` out of the packed buffer.
///
/// Reads the `gaussian_words` binding directly rather than taking it as an
/// argument: WGSL does not allow a storage pointer to cross a function
/// boundary, so the binding is declared by the including shader and referenced
/// here by name. `index` is an absolute gaussian slot, so callers add their
/// span offset before calling.
fn load_gaussian(index: u32) -> Gaussian {
    // 18 bytes per record: 4.5 u32 words. Two records span exactly 9 words, so
    // the phase alternates and a record either starts at a word boundary or
    // halfway into one.
    let half_index = index * 9u;          // in u16 units

    var raw: array<f32, 9>;
    for (var i = 0u; i < 9u; i = i + 1u) {
        let h = half_index + i;
        let word = gaussian_words[h / 2u];
        // Low half for an even u16 index, high half for an odd one.
        let bits = select(word & 0xFFFFu, word >> 16u, (h & 1u) == 1u);
        raw[i] = unpack_f16(bits);
    }

    var g: Gaussian;
    g.mean = vec2<f32>(raw[0], raw[1]);
    // Stored as log-scale so the fit could move across orders of magnitude;
    // the renderer wants the linear standard deviation.
    g.scale = vec2<f32>(exp(raw[2]), exp(raw[3]));
    g.rotation = raw[4];
    g.color = vec3<f32>(raw[5], raw[6], raw[7]);
    g.opacity = raw[8];
    return g;
}

/// Decodes IEEE 754 binary16 from the low 16 bits of `bits`.
///
/// WGSL 1.0 without the `f16` extension has no half type, so this is done
/// arithmetically. Subnormals and infinities are handled explicitly because a
/// fitted file can legitimately contain very small scales, and treating a
/// subnormal as zero would collapse a gaussian to a point.
fn unpack_f16(bits: u32) -> f32 {
    let sign = select(1.0, -1.0, (bits >> 15u) == 1u);
    let exponent = (bits >> 10u) & 0x1Fu;
    let mantissa = bits & 0x3FFu;

    if (exponent == 0u) {
        // Subnormal: no implicit leading 1.
        return sign * f32(mantissa) * 5.9604644775390625e-8;  // 2^-24
    }
    if (exponent == 31u) {
        // Inf/NaN cannot come from a valid fit; clamping keeps a corrupt file
        // from poisoning the whole frame with NaN.
        return select(sign * 65504.0, 0.0, mantissa != 0u);
    }
    let scale = exp2(f32(i32(exponent) - 15));
    return sign * scale * (1.0 + f32(mantissa) * 0.0009765625);  // 1/1024
}

// ---------------------------------------------------------------------------
// Random number generation (reference random.cuh)
// ---------------------------------------------------------------------------

fn hash32(value: u32) -> u32 {
    var x = value;
    x = x ^ (x >> 16u);
    x = x * 0x7feb352du;
    x = x ^ (x >> 15u);
    x = x * 0x846ca68bu;
    x = x ^ (x >> 16u);
    return x;
}

/// Per-invocation seed, decorrelated across both index and frame so a static
/// camera does not keep resampling one fixed pattern (which reads as fixed
/// grain rather than as noise that averages away).
fn make_seed(index: u32, frame: u32) -> vec2<u32> {
    let C1 = 0x9E3779B9u;
    let C2 = 0xBB67AE85u;
    let C3 = 0x3C6EF372u;
    let C4 = 0xA54FF53Au;

    var h1 = hash32(index ^ (frame * C1));
    var h2 = hash32((index * C2) ^ frame);
    h1 = h1 ^ (h2 * C3);
    h2 = h2 ^ (h1 * C4);
    return vec2<u32>(h1, h2);
}

fn pcg2d_uint(seed: vec2<u32>) -> vec2<u32> {
    var s = seed;
    s.x = s.x * 1664525u + 1013904223u;
    s.y = s.y * 1664525u + 1013904223u;
    s.x = s.x + s.y * 1664525u;
    s.y = s.y + s.x * 1664525u;
    s.x = s.x ^ (s.x >> 16u);
    s.y = s.y ^ (s.y >> 16u);
    s.x = s.x + s.y * 1664525u;
    s.y = s.y + s.x * 1664525u;
    s.x = s.x ^ (s.x >> 16u);
    s.y = s.y ^ (s.y >> 16u);
    return s;
}

/// Advances `state` and returns two uniforms in [0, 1).
fn pcg2d(state: ptr<function, vec2<u32>>) -> vec2<f32> {
    *state = pcg2d_uint(*state);
    let RECIPROCAL_2E32 = 2.3283064365387e-10;
    return vec2<f32>(f32((*state).x) * RECIPROCAL_2E32, f32((*state).y) * RECIPROCAL_2E32);
}

fn box_muller(u1: f32, u2: f32) -> vec2<f32> {
    let r = sqrt(max(-2.0 * log(clamp(u1, 1.0e-37, 1.0)), 0.0));
    let theta = TWO_PI * u2;
    return vec2<f32>(r * cos(theta), r * sin(theta));
}

/// Dilogarithm Li2(x), polynomial fit from the reference.
fn dilog(x: f32) -> f32 {
    var y = -6.09201442e-01;
    y = fma(y, x, 1.79126616e+00);
    y = fma(y, x, -2.14953223e+00);
    y = fma(y, x, 1.26304372e+00);
    y = fma(y, x, -4.59069895e-01);
    y = fma(y, x, -1.87417414e-01);
    y = fma(y, x, 1.99603130e+00);
    y = fma(y, x, 5.99669467e-05);

    let s = 1.0 - x;
    if (s > 0.0) {
        y = y + s * log(max(s, 1.0e-37));
    }
    return y;
}

/// Inverse dilogarithm, polynomial fit from the reference. Li2(1) = pi^2/6.
fn inv_dilog(x: f32) -> f32 {
    let LI2_MAX = 1.6449340668482264;
    let t = min(x / LI2_MAX, 1.0);

    var y = -1.27463503e+01;
    y = fma(y, t, 5.88993459e+01);
    y = fma(y, t, -1.16025780e+02);
    y = fma(y, t, 1.26945827e+02);
    y = fma(y, t, -8.43108826e+01);
    y = fma(y, t, 3.48799862e+01);
    y = fma(y, t, -8.89606235e+00);
    y = fma(y, t, 1.38640936e+00);
    y = fma(y, t, -7.80640876e-01);
    y = fma(y, t, 1.64841888e+00);
    y = fma(y, t, -2.82836687e-05);
    return y;
}

/// Opacity-corrected Box-Muller: samples the 2D gaussian *conditioned* on the
/// point actually being splatted.
///
/// Naive sampling plus per-sample rejection at `alpha` underestimates the
/// probability of splatting nothing whenever several points land on the same
/// pixel, which shows up as semi-transparent surfaces reading too opaque. The
/// inverse-dilogarithm transform keeps that probability exactly `1 - alpha`.
fn corrected_box_muller(u1: f32, u2: f32, alpha: f32) -> vec2<f32> {
    var a = (1.0 / max(alpha, 1.0e-37)) * inv_dilog((1.0 - u1) * dilog(alpha));
    a = clamp(a, 1.0e-37, 1.0);
    let r = sqrt(max(-2.0 * log(a), 0.0));
    let theta = TWO_PI * u2;
    return vec2<f32>(r * cos(theta), r * sin(theta));
}

/// Poisson draw via Giles' QN3 normal asymptotic approximation
/// (Giles, M.B. (2016), Algorithm 955, ACM TOMS 42(1)).
///
/// The approximation degrades for small lambda, where the reference relies on
/// the same behaviour: point counts there are 0 or 1 and the error is not
/// visible against the stochastic noise already present.
fn poisson(state: ptr<function, vec2<u32>>, lambda: f32) -> u32 {
    let u = pcg2d(state);
    let w = box_muller(u.x, u.y).x;
    let w2 = w * w;
    let w3 = w2 * w;
    let w4 = w2 * w2;

    let s = sqrt(lambda);
    let inv_s = 1.0 / s;
    let inv_l = 1.0 / lambda;

    var kf = lambda + s * w + (w2 - 1.0) / 6.0;
    kf = kf + inv_s * (-(1.0 / 36.0) * w - (1.0 / 72.0) * w3);
    kf = kf + inv_l * (-(8.0 / 405.0) + (7.0 / 810.0) * w2 + (1.0 / 270.0) * w4);

    return u32(max(round(kf), 0.0));
}

/// Rounds `x` to an integer, choosing between the neighbours with probability
/// matching the fraction, so the expectation is preserved.
fn stochastic_round(x: f32, u: f32) -> u32 {
    let base = floor(x);
    let frac = x - base;
    let rounded = select(base, base + 1.0, u < frac);
    return u32(max(rounded, 0.0));
}

// ---------------------------------------------------------------------------
// Depth packing (reference linalg.cuh convert_view_depth)
// ---------------------------------------------------------------------------

/// Normalizes a view-space distance into the 28-bit depth field.
fn pack_view_depth(view_z: f32, near_plane: f32, far_plane: f32) -> u64 {
    let normalized = clamp((abs(view_z) - near_plane) / (far_plane - near_plane), 0.0, 1.0);
    return u64(u32(normalized * f32(DEPTH_MAX))) << DEPTH_SHIFT;
}

/// Packs a linear colour into the three 8-bit channels.
fn pack_color(color: vec3<f32>) -> u64 {
    let quantized = vec3<u32>(clamp(color, vec3<f32>(0.0), vec3<f32>(1.0))
        * f32(COLOR_CHANNEL_MAX));
    return (u64(quantized.r) << 16u) | (u64(quantized.g) << 8u) | u64(quantized.b);
}

/// Unpacks the three colour channels back to 0..1.
///
/// Paired with `pack_color` so the two layouts cannot drift apart -- an
/// unpack that disagreed would decode every colour wrongly while still
/// producing a plausible-looking image.
fn unpack_color(value: u64) -> vec3<f32> {
    return vec3<f32>(
        f32(u32((value >> 16u) & u64(COLOR_CHANNEL_MAX))),
        f32(u32((value >> 8u) & u64(COLOR_CHANNEL_MAX))),
        f32(u32(value & u64(COLOR_CHANNEL_MAX))),
    ) * (1.0 / f32(COLOR_CHANNEL_MAX));
}
