// Shared helpers for the HUD materials. Distances and positions are in
// logical pixels; `scale` converts them to physical pixels for anti-aliasing.
#define_import_path spatial_hud::common

const SQRT_2: f32 = 1.41421356;
const TAU: f32 = 6.28318531;

// HUD shaders take sRGB colors and composite in sRGB, like the design's CSS.
// The UI target is linear, so results are encoded with `encode`.

// sRGB to linear transfer, per channel.
fn to_linear(srgb: vec3<f32>) -> vec3<f32> {
    let low = srgb / 12.92;
    let high = pow(max((srgb + 0.055) / 1.055, vec3(0.0)), vec3(2.4));
    return select(high, low, srgb <= vec3(0.04045));
}

// Premultiplied "source over destination".
fn over(dst: vec4<f32>, src_straight: vec4<f32>) -> vec4<f32> {
    let a = clamp(src_straight.a, 0.0, 1.0);
    return vec4(src_straight.rgb * a + dst.rgb * (1.0 - a), a + dst.a * (1.0 - a));
}

// Premultiplied sRGB to the straight-alpha linear color the UI pipeline
// blends.
fn encode(color: vec4<f32>) -> vec4<f32> {
    if color.a <= 0.0 {
        return vec4(0.0);
    }
    return vec4(to_linear(color.rgb / color.a), color.a);
}

// Coverage of a shape at signed logical distance `d`, anti-aliased over one
// physical pixel.
fn coverage(d: f32, scale: f32) -> f32 {
    return clamp(0.5 - d * scale, 0.0, 1.0);
}

// Abramowitz-Stegun style erf approximation.
fn erf(x: f32) -> f32 {
    let s = sign(x);
    let a = abs(x);
    var r = 1.0 + (0.278393 + (0.230389 + 0.078108 * a * a) * a) * a;
    r = r * r;
    return s - s / (r * r);
}

// Opacity of a Gaussian-blurred edge at signed distance `d` (negative
// inside), matching a CSS shadow of the given blur radius.
fn soft_edge(d: f32, blur: f32) -> f32 {
    let sigma = max(blur * 0.5, 0.001);
    return 0.5 - 0.5 * erf(d / (sigma * SQRT_2));
}

fn segment_distance(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let along = b - a;
    let len2 = dot(along, along);
    if len2 <= 1e-6 {
        return distance(p, a);
    }
    let t = clamp(dot(p - a, along) / len2, 0.0, 1.0);
    return distance(p, a + along * t);
}

// Index of the corner whose quadrant holds `centered`: TL, TR, BR, BL.
fn corner_index(centered: vec2<f32>) -> i32 {
    if centered.y < 0.0 {
        return select(0, 1, centered.x >= 0.0);
    }
    return select(3, 2, centered.x >= 0.0);
}

fn pick(v: vec4<f32>, index: i32) -> f32 {
    switch index {
        case 0: { return v.x; }
        case 1: { return v.y; }
        case 2: { return v.z; }
        default: { return v.w; }
    }
}

fn rounded_corner_distance(local: vec2<f32>, half: vec2<f32>, radius: f32) -> f32 {
    let q = local - half + vec2(radius);
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

fn chamfered_corner_distance(local: vec2<f32>, half: vec2<f32>, cut: f32) -> f32 {
    let top = vec2(half.x - cut, half.y);
    let side = vec2(half.x, half.y - cut);
    let d = min(
        min(segment_distance(local, vec2(0.0, half.y), top), segment_distance(local, top, side)),
        segment_distance(local, side, vec2(half.x, 0.0)),
    );
    let inside = local.x <= half.x && local.y <= half.y && local.x + local.y <= half.x + half.y - cut;
    return select(d, -d, inside);
}

// Twin of `CornerShape::distance`: signed distance from the outline of a
// `size` node with per-corner radii and 45-degree cuts, the cuts' vertices
// rounded by `soften`. `p` is relative to the node's upper-left corner.
fn corner_shape_distance(
    p: vec2<f32>,
    size: vec2<f32>,
    radii: vec4<f32>,
    chamfers: vec4<f32>,
    soften: f32,
) -> f32 {
    let half = size * 0.5;
    let centered = p - half;
    let corner = corner_index(centered);
    let limit = max(min(half.x, half.y), 0.0);
    let radius = clamp(pick(radii, corner), 0.0, limit);
    let chamfer = clamp(pick(chamfers, corner), 0.0, limit);
    let local = abs(centered);
    if chamfer <= 0.0 {
        return rounded_corner_distance(local, half, radius);
    }
    let s = clamp(soften, 0.0, chamfer * 0.5);
    let cut = max(chamfer - s * (2.0 - SQRT_2), 0.0);
    return chamfered_corner_distance(local, half - vec2(s), cut) - s;
}

// Distance to the 45-degree cut of `corner`, and the position along it in
// 0..1 (from the edge it leaves clockwise-first to the next).
fn chamfer_segment(p: vec2<f32>, size: vec2<f32>, corner: i32, cut: f32) -> vec2<f32> {
    var a: vec2<f32>;
    var b: vec2<f32>;
    switch corner {
        case 0: { a = vec2(0.0, cut); b = vec2(cut, 0.0); }
        case 1: { a = vec2(size.x - cut, 0.0); b = vec2(size.x, cut); }
        case 2: { a = vec2(size.x, size.y - cut); b = vec2(size.x - cut, size.y); }
        default: { a = vec2(cut, size.y); b = vec2(0.0, size.y - cut); }
    }
    let along = b - a;
    let t = clamp(dot(p - a, along) / max(dot(along, along), 1e-6), 0.0, 1.0);
    return vec2(distance(p, a + along * t), t);
}

// Hash-based value noise in 0..1, for procedural grain.
fn hash21(p: vec2<f32>) -> f32 {
    var q = fract(p * vec2(123.34, 456.21));
    q += dot(q, q + 45.32);
    return fract(q.x * q.y);
}

fn value_noise(p: vec2<f32>) -> f32 {
    let cell = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash21(cell);
    let b = hash21(cell + vec2(1.0, 0.0));
    let c = hash21(cell + vec2(0.0, 1.0));
    let d = hash21(cell + vec2(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

// Two-octave fractal noise like the design's SVG turbulence grain, whose
// opacity stays close to its mean: a faint, even lift with fine speckle.
fn grain(p: vec2<f32>) -> f32 {
    let n = value_noise(p * 1.2) * 0.65 + value_noise(p * 2.4 + 17.0) * 0.35;
    return 0.35 + 0.3 * n;
}
