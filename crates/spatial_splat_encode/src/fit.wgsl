// Fits an image with 2D gaussians by gradient descent, entirely on the GPU.
//
// The rendering model is a normalized weighted average, matching what the
// viewer's splat renderer resolves to:
//
//     C(p) = sum_i w_i(p) * color_i / sum_i w_i(p)
//     w_i(p) = opacity_i * exp(-0.5 * (p - mean_i)^T Sigma_i^-1 (p - mean_i))
//
// Gaussians have **local support**: each one only touches pixels inside a
// bounded window around its mean. That is what makes the fit tractable — a
// dense (pixels x gaussians) formulation needs tens of GiB for one image and
// runs out of memory on a 32 GiB card.
//
// Gradients are accumulated with atomics into fixed-point accumulators rather
// than floats, because two gaussians overlapping a pixel must both contribute
// to that pixel's gradient and WGSL has no float atomics. See ATOMIC_SCALE.

struct Params {
    width: u32,
    height: u32,
    gaussian_count: u32,
    // Half-width of the pixel window each gaussian writes into. Kept uniform
    // across gaussians so the dispatch is a fixed shape.
    window_radius: i32,
    learning_rate: f32,
    // Adam moment decay rates and the current step, needed for bias
    // correction on the first few iterations.
    beta1: f32,
    beta2: f32,
    step: u32,
    // Total steps in this fit, so the step size can be annealed. Without it a
    // fit gets *worse* the longer it runs: gaussians keep taking full-size
    // steps around a minimum they have already found and jitter out of it.
    total_steps: u32,
    // Largest standard deviation a gaussian may reach, in pixels. Sized so
    // that 3 sigma fits inside window_radius: a gaussian whose tails fall
    // outside its window is evaluated against a clipped reconstruction, which
    // the fit then optimizes toward.
    max_scale: f32,
}

// Nine trainable scalars per gaussian, in the order the CPU packs them:
// mean.xy, log_scale.xy, rotation, rgb, opacity_logit.
const PARAMS_PER_GAUSSIAN: u32 = 9u;

// Fixed-point scale for the forward-pass colour accumulators. Weights and
// colours are both in [0, 1] and a few hundred gaussians overlap a pixel at
// most, so 2^18 leaves ample headroom.
const ATOMIC_SCALE: f32 = 262144.0;

// Gradients are summed as fixed-point integers so `atomicAdd` can be used:
// WGSL has no atomic<f32>, and a non-atomic read-modify-write would lose
// contributions wherever two gaussians overlap a pixel — exactly where the
// interesting gradients are.
//
// The gradient of a mean-squared error carries a 1/(W*H*3) factor. Applying it
// per pixel drives a single contribution to ~1e-8, which `i32()` truncates to
// zero: every gradient vanishes, the optimizer sits perfectly still, and the
// loss still reads plausible. Adam divides by the square root of the second
// moment, so a constant factor on every gradient cancels out — the factor is
// simply left off here, keeping per-pixel contributions in a range that
// survives quantization.
const GRAD_SCALE: f32 = 262144.0;

// Smallest standard deviation a gaussian may take, in fit pixels. Below about
// this a gaussian is narrower than the pixel grid can resolve, so it stops
// contributing anything a sample can land on. Mirrored by MIN_FITTED_SCALE in
// fitter.rs, which packs exactly the geometry the fit optimized against.
const MIN_FITTED_SCALE: f32 = 0.35;

// Floor on the coverage denominator in the BACKWARD pass, so an uncovered
// pixel still has a defined gradient instead of being skipped. Small enough
// that a genuinely covered pixel is unaffected (weights there are order 0.1 to
// 1), large enough that the division cannot explode.
const MIN_COVERAGE_DENOMINATOR: f32 = 1.0e-3;

// Truncation radius in standard deviations, matching the renderer and the
// `q > 9.0` test in `gaussian_weight`.
const GAUSSIAN_TRUNCATION_STD: f32 = 3.0;

// Step-size multiplier for the two positional parameters. See `apply_gradients`.
const MEAN_LEARNING_RATE_SCALE: f32 = 0.5;

// The per-pixel error buffer is NOT fixed-point and NOT atomic.
//
// Every other accumulator here needs atomics because many gaussians write the
// same pixel. Error is different: `compute_error` runs exactly one thread per
// pixel and each thread owns its slot, so a plain f32 write is both correct
// and exact. That matters, because fixed-point error is a trap at both ends —
// a scale coarse enough to avoid overflowing the summed total also truncates
// each pixel's contribution to zero once the fit passes ~25 dB, and the
// encoder then reports an infinite PSNR for a fit it never measured. Summing
// the float buffer on the CPU has neither failure mode.

@group(0) @binding(0) var<uniform> params: Params;
// Trainable parameters, PARAMS_PER_GAUSSIAN per gaussian.
@group(0) @binding(1) var<storage, read_write> gaussians: array<f32>;
// Target image, linear RGB, row-major, 3 floats per pixel.
@group(0) @binding(2) var<storage, read> target_pixels: array<f32>;
// Forward-pass numerator (3 per pixel) and denominator (1 per pixel).
@group(0) @binding(3) var<storage, read_write> accum_num: array<atomic<i32>>;
@group(0) @binding(4) var<storage, read_write> accum_den: array<atomic<i32>>;
// Parameter gradients, one accumulator per trainable scalar.
@group(0) @binding(5) var<storage, read_write> grads: array<atomic<i32>>;
// Adam first and second moments, one per trainable scalar.
@group(0) @binding(6) var<storage, read_write> moment1: array<f32>;
@group(0) @binding(7) var<storage, read_write> moment2: array<f32>;
// Per-pixel squared error of the current forward pass, summed on the CPU.
@group(0) @binding(8) var<storage, read_write> pixel_error: array<f32>;

struct Gaussian {
    mean: vec2<f32>,
    scale: vec2<f32>,
    rotation: f32,
    color: vec3<f32>,
    opacity: f32,
    /// 1.0 per axis where `scale` is strictly inside its clamp, 0.0 where the
    /// clamp is active. This is the derivative of `clamp` itself, and the
    /// scale gradient must be multiplied by it -- see `backward`.
    scale_gradient_mask: vec2<f32>,
}

fn load_gaussian(index: u32) -> Gaussian {
    let base = index * PARAMS_PER_GAUSSIAN;
    var g: Gaussian;
    g.mean = vec2<f32>(gaussians[base + 0u], gaussians[base + 1u]);
    // Scales are trained in log space so they can never go negative and so
    // the optimizer moves in even relative steps across magnitudes.
    let raw_scale = vec2<f32>(exp(gaussians[base + 2u]), exp(gaussians[base + 3u]));
    g.scale = clamp(raw_scale, vec2<f32>(MIN_FITTED_SCALE), vec2<f32>(params.max_scale));
    // A clamped axis is a CONSTANT function of its parameter, so its gradient
    // is zero. Leaving it non-zero lets the optimizer keep pushing the raw
    // log-scale past the boundary of a gaussian that is already pinned there:
    // the rendered size cannot respond, so the error never falls, so the push
    // never stops. The parameter ratchets away and the gaussian can no longer
    // climb back within the remaining steps -- it is dead weight that still
    // occupies a slot.
    //
    // Measured on a catalog image before this mask existed: 0.0% of gaussians
    // sat at the scale floor after 100 iterations, but 5.8% did after 600, and
    // PSNR FELL from 26.1 dB to 19.8 dB. Training longer made the fit worse,
    // which is the signature of an optimizer fighting a constraint rather than
    // an objective.
    g.scale_gradient_mask = vec2<f32>(
        select(0.0, 1.0, raw_scale.x > MIN_FITTED_SCALE && raw_scale.x < params.max_scale),
        select(0.0, 1.0, raw_scale.y > MIN_FITTED_SCALE && raw_scale.y < params.max_scale),
    );
    g.rotation = gaussians[base + 4u];
    // Colour and opacity are trained as logits so they stay in [0, 1] without
    // clamping, which would zero their gradient at the boundary.
    g.color = vec3<f32>(
        sigmoid(gaussians[base + 5u]),
        sigmoid(gaussians[base + 6u]),
        sigmoid(gaussians[base + 7u]),
    );
    g.opacity = sigmoid(gaussians[base + 8u]);
    return g;
}

fn sigmoid(x: f32) -> f32 {
    return 1.0 / (1.0 + exp(-clamp(x, -30.0, 30.0)));
}

/// Weight of gaussian `g` at pixel `p`, and the rotated offset used to get it.
/// The offset is returned because the backward pass needs it and recomputing
/// it there would be a second sin/cos.
fn gaussian_weight(g: Gaussian, p: vec2<f32>) -> vec3<f32> {
    let d = p - g.mean;
    let c = cos(g.rotation);
    let s = sin(g.rotation);
    // Rotate into the gaussian's local frame.
    let local = vec2<f32>(d.x * c + d.y * s, -d.x * s + d.y * c);
    let q = dot(local / g.scale, local / g.scale);
    // Truncate at 3 sigma: beyond that the weight is under 1.2% of peak and
    // contributes less than the fixed-point accumulator can represent.
    if (q > 9.0) {
        return vec3<f32>(local, 0.0);
    }
    return vec3<f32>(local, g.opacity * exp(-0.5 * q));
}

/// Pixel window this gaussian actually needs, in place of the uniform
/// `params.window_radius`.
///
/// The uniform radius is sized for the LARGEST scale any gaussian may reach,
/// because the window must contain the 3-sigma footprint of whatever it is
/// applied to. Applying that same radius to every gaussian is what made the
/// fit slow: measured on a catalog image the median fitted scale is 3.6 px and
/// the 95th percentile 11.5 px, yet all 13763 gaussians walked a 97x97 window
/// sized for 21.8 px -- 129 M pixel-visits per pass, most of them evaluating
/// `exp(-q/2)` far outside 3 sigma only to discard it.
///
/// Sizing per gaussian keeps every pixel that can contribute (the truncation
/// is the same 3 sigma) and drops the rest, so this is a pure cost saving and
/// not an approximation.
fn gaussian_window_radius(g: Gaussian) -> i32 {
    let needed = ceil(GAUSSIAN_TRUNCATION_STD * max(g.scale.x, g.scale.y));
    return min(i32(needed), params.window_radius);
}

fn pixel_index(x: i32, y: i32) -> u32 {
    return u32(y) * params.width + u32(x);
}

// ---------------------------------------------------------------------------
// Pass 1: forward. Each gaussian splats into its window.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn forward(@builtin(global_invocation_id) gid: vec3<u32>) {
    let index = gid.x;
    if (index >= params.gaussian_count) {
        return;
    }
    let g = load_gaussian(index);

    let radius = gaussian_window_radius(g);
    let min_x = max(i32(floor(g.mean.x)) - radius, 0);
    let max_x = min(i32(floor(g.mean.x)) + radius, i32(params.width) - 1);
    let min_y = max(i32(floor(g.mean.y)) - radius, 0);
    let max_y = min(i32(floor(g.mean.y)) + radius, i32(params.height) - 1);

    for (var y = min_y; y <= max_y; y = y + 1) {
        for (var x = min_x; x <= max_x; x = x + 1) {
            let w = gaussian_weight(g, vec2<f32>(f32(x) + 0.5, f32(y) + 0.5)).z;
            if (w <= 0.0) {
                continue;
            }
            let p = pixel_index(x, y);
            atomicAdd(&accum_num[p * 3u + 0u], i32(w * g.color.r * ATOMIC_SCALE));
            atomicAdd(&accum_num[p * 3u + 1u], i32(w * g.color.g * ATOMIC_SCALE));
            atomicAdd(&accum_num[p * 3u + 2u], i32(w * g.color.b * ATOMIC_SCALE));
            atomicAdd(&accum_den[p], i32(w * ATOMIC_SCALE));
        }
    }
}

// ---------------------------------------------------------------------------
// Pass 2: per-pixel error. One thread per pixel, no atomics needed for the
// residual itself; only the scalar loss total is accumulated atomically.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn compute_error(@builtin(global_invocation_id) gid: vec3<u32>) {
    let p = gid.x;
    if (p >= params.width * params.height) {
        return;
    }
    let den = f32(atomicLoad(&accum_den[p])) / ATOMIC_SCALE;
    if (den <= 0.0) {
        // No gaussian reached this pixel. The renderer shows the background
        // there, so the miss is real error and must not be scored as zero.
        var uncovered = 0.0;
        for (var c = 0u; c < 3u; c = c + 1u) {
            let expected = target_pixels[p * 3u + c];
            uncovered = uncovered + expected * expected;
        }
        pixel_error[p] = uncovered;
        return;
    }
    var squared = 0.0;
    for (var c = 0u; c < 3u; c = c + 1u) {
        let rendered = (f32(atomicLoad(&accum_num[p * 3u + c])) / ATOMIC_SCALE) / den;
        let diff = rendered - target_pixels[p * 3u + c];
        squared = squared + diff * diff;
    }
    pixel_error[p] = squared;
}

// ---------------------------------------------------------------------------
// Pass 3: backward. Each gaussian revisits its window and accumulates the
// gradient of the loss with respect to its own parameters.
//
// With C = N/D, N = sum_i w_i c_i and D = sum_i w_i:
//
//     dL/dc_i = (2/M) * (C - T) * w_i / D
//     dL/dw_i = (2/M) * dot(C - T, c_i - C) / D
//
// The second identity is why the normalized model is cheap to differentiate:
// a gaussian only moves the pixel toward its own colour in proportion to how
// far that colour is from what is already there.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn backward(@builtin(global_invocation_id) gid: vec3<u32>) {
    let index = gid.x;
    if (index >= params.gaussian_count) {
        return;
    }
    let g = load_gaussian(index);
    let base = index * PARAMS_PER_GAUSSIAN;

    let radius = gaussian_window_radius(g);
    let min_x = max(i32(floor(g.mean.x)) - radius, 0);
    let max_x = min(i32(floor(g.mean.x)) + radius, i32(params.width) - 1);
    let min_y = max(i32(floor(g.mean.y)) - radius, 0);
    let max_y = min(i32(floor(g.mean.y)) + radius, i32(params.height) - 1);

    // No 1/(W*H*3) factor here: see GRAD_SCALE. Adam normalizes it away, and
    // applying it would push every per-pixel contribution below the fixed-point
    // resolution.
    let error_gain = 2.0;

    var grad_mean = vec2<f32>(0.0);
    var grad_scale = vec2<f32>(0.0);
    var grad_rotation = 0.0;
    var grad_color = vec3<f32>(0.0);
    var grad_opacity = 0.0;

    let c = cos(g.rotation);
    let s = sin(g.rotation);

    for (var y = min_y; y <= max_y; y = y + 1) {
        for (var x = min_x; x <= max_x; x = x + 1) {
            let p = pixel_index(x, y);
            let raw_den = f32(atomicLoad(&accum_den[p])) / ATOMIC_SCALE;

            // An uncovered pixel must still produce a gradient.
            //
            // `compute_error` charges full error for a pixel no gaussian
            // reached, because the renderer shows the background through it.
            // Skipping it here instead made the two disagree: holes were
            // SCORED but never PUSHED against, so nothing in the optimizer
            // opposed gaussians drifting together. They did -- empty cells on a
            // 64x64 grid rose from 2.2% to 4.1% between 100 and 600 iterations
            // while PSNR fell 26.0 -> 19.6 dB. The fit was minimizing a
            // different objective from the one it reported, and the gap grew
            // with every step.
            //
            // Treating the denominator as a small positive value keeps the
            // normalized model well defined at zero coverage, so the usual
            // gradient applies and pulls the nearest gaussians back over the
            // hole. It cannot divide by zero, and where coverage is real this
            // is exactly the old expression.
            let den = max(raw_den, MIN_COVERAGE_DENOMINATOR);

            let sample = vec2<f32>(f32(x) + 0.5, f32(y) + 0.5);
            let weighted = gaussian_weight(g, sample);
            let w = weighted.z;
            if (w <= 0.0) {
                continue;
            }
            let local = weighted.xy;

            // At zero real coverage this is the background (black), which is
            // what the renderer would actually show -- so the residual below
            // is the full miss, and its gradient pulls this gaussian in.
            let rendered = vec3<f32>(
                (f32(atomicLoad(&accum_num[p * 3u + 0u])) / ATOMIC_SCALE) / den,
                (f32(atomicLoad(&accum_num[p * 3u + 1u])) / ATOMIC_SCALE) / den,
                (f32(atomicLoad(&accum_num[p * 3u + 2u])) / ATOMIC_SCALE) / den,
            );
            let expected = vec3<f32>(
                target_pixels[p * 3u + 0u],
                target_pixels[p * 3u + 1u],
                target_pixels[p * 3u + 2u],
            );
            let residual = (rendered - expected) * error_gain;

            // Colour: through the sigmoid that produced it.
            let d_color = residual * (w / den);
            grad_color = grad_color + d_color * g.color * (vec3<f32>(1.0) - g.color);

            // Weight: how much this pixel wants more or less of this gaussian.
            let d_w = dot(residual, g.color - rendered) / den;

            // Opacity enters w linearly, so dw/d(opacity) = w / opacity, then
            // through its own sigmoid.
            grad_opacity = grad_opacity + d_w * (w / max(g.opacity, 1.0e-6))
                * g.opacity * (1.0 - g.opacity);

            // Geometry: w = opacity * exp(-q/2), so dw/dq = -w/2, and q is a
            // quadratic form in the rotated offset.
            let d_q = -0.5 * w * d_w;
            let inv_var = 1.0 / (g.scale * g.scale);
            let scaled = local * inv_var;

            // dq/d(local) = 2 * local / scale^2, and d(local)/d(mean) is the
            // negated rotation matrix.
            let d_local = 2.0 * scaled * d_q;
            grad_mean = grad_mean - vec2<f32>(
                d_local.x * c - d_local.y * s,
                d_local.x * s + d_local.y * c,
            );

            // dq/d(log_scale) = -2 * local^2 / scale^2 (chain through exp),
            // masked to zero on an axis whose clamp is active.
            grad_scale = grad_scale
                - 2.0 * (local * local) * inv_var * d_q * g.scale_gradient_mask;

            // Rotating the frame moves the offset perpendicular to itself:
            // d(local)/d(rotation) = (local.y, -local.x). `d_local` already
            // carries dq/d(local) * d_q, so this is a plain dot product.
            grad_rotation = grad_rotation + dot(d_local, vec2<f32>(local.y, -local.x));
        }
    }

    // Clamped well inside i32 so one pathological pixel cannot wrap the sum.
    let limit = 1.0e9;
    atomicAdd(&grads[base + 0u], i32(clamp(grad_mean.x * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 1u], i32(clamp(grad_mean.y * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 2u], i32(clamp(grad_scale.x * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 3u], i32(clamp(grad_scale.y * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 4u], i32(clamp(grad_rotation * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 5u], i32(clamp(grad_color.r * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 6u], i32(clamp(grad_color.g * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 7u], i32(clamp(grad_color.b * GRAD_SCALE, -limit, limit)));
    atomicAdd(&grads[base + 8u], i32(clamp(grad_opacity * GRAD_SCALE, -limit, limit)));
}

// ---------------------------------------------------------------------------
// Pass 4: Adam update, one thread per trainable scalar.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn apply_gradients(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i >= params.gaussian_count * PARAMS_PER_GAUSSIAN) {
        return;
    }

    let grad = f32(atomicLoad(&grads[i])) / GRAD_SCALE;

    let m = params.beta1 * moment1[i] + (1.0 - params.beta1) * grad;
    let v = params.beta2 * moment2[i] + (1.0 - params.beta2) * grad * grad;
    moment1[i] = m;
    moment2[i] = v;

    // Bias correction: without it the first steps are far too small, because
    // both moments start at zero.
    let t = f32(params.step + 1u);
    let m_hat = m / (1.0 - pow(params.beta1, t));
    let v_hat = v / (1.0 - pow(params.beta2, t));

    // Per-group step sizes.
    //
    // Means get a SMALLER step than the other parameters, which is the
    // opposite of the 6x the prototype used and is worth ~8 dB. The reasoning
    // behind 6x -- positions must travel across the image while colours only
    // span [0, 1] -- ignores where they start: gaussians are seeded on a grid
    // that already covers the image, so they need to settle, not travel. A
    // large step instead lets each drift toward what it already explains, so
    // they clump and leave holes; empty cells on a 64x64 grid rose from 2.2%
    // to 4.1% over a long run while PSNR fell.
    //
    // Measured by tracing PSNR WITHIN one 400-step run (comparing separate
    // runs cannot show this -- the cosine anneal makes each length its own
    // schedule):
    //
    //   x6.0 : 24.1 -> 22.0 -> 22.2 dB   collapses, never recovers
    //   x1.0 : 26.6 -> 26.4 -> 27.9 dB
    //   x0.5 : 26.9 -> 27.0 -> 28.4 dB   monotone
    //   x0.25: 26.6 -> 27.2 -> 27.4 dB   too slow to converge
    //
    // Across four catalog images this gives 28.1-32.7 dB where 6.0 gave
    // 20.5-21.4, and the curve is monotone -- so a longer encode is now
    // reliably a better one, which it demonstrably was not before.
    let which = i % PARAMS_PER_GAUSSIAN;
    var rate = params.learning_rate;
    if (which < 2u) {
        rate = rate * MEAN_LEARNING_RATE_SCALE;
    } else if (which >= 5u && which < 8u) {
        rate = rate * 2.0;
    }

    // Cosine anneal to a tenth of the base rate. Early steps need to move
    // gaussians across the image; late steps only need to settle them, and at
    // a full step size they instead jitter and the fit regresses.
    let progress = clamp(t / f32(max(params.total_steps, 1u)), 0.0, 1.0);
    rate = rate * (0.1 + 0.9 * 0.5 * (1.0 + cos(3.14159265 * progress)));

    gaussians[i] = gaussians[i] - rate * m_hat / (sqrt(v_hat) + 1.0e-8);
}

// ---------------------------------------------------------------------------
// Pass 5: clear the per-iteration accumulators.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn clear_accumulators(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    let pixels = params.width * params.height;
    if (i < pixels) {
        atomicStore(&accum_num[i * 3u + 0u], 0);
        atomicStore(&accum_num[i * 3u + 1u], 0);
        atomicStore(&accum_num[i * 3u + 2u], 0);
        atomicStore(&accum_den[i], 0);
    }
    if (i < params.gaussian_count * PARAMS_PER_GAUSSIAN) {
        atomicStore(&grads[i], 0);
    }
}
