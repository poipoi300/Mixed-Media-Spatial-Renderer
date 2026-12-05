// Machined cap button: recessed socket, drop-shadowed cap with a conic
// brushed-metal face, lathe rings, hot spot, rims and an optional lamp.
#import bevy_ui::ui_vertex_output::UiVertexOutput
#import spatial_hud::common::{TAU, coverage, over, soft_edge, encode}

struct CapButton {
    face: array<vec4<f32>, 4>,
    seat: array<vec4<f32>, 2>,
    hot_spot: vec4<f32>,
    rim: vec4<f32>,
    ring: vec4<f32>,
    led: vec4<f32>,
    geometry: vec4<f32>,
    shadow: vec4<f32>,
    params: vec4<f32>,
    extra: vec4<f32>,
}

@group(1) @binding(0) var<uniform> m: CapButton;

// The design's conic face starts at 205 degrees, clockwise from up.
const CONIC_START: f32 = 205.0 / 360.0;
const LATHE_PITCH: f32 = 2.6;

fn with_alpha(color: vec4<f32>, alpha: f32) -> vec4<f32> {
    return vec4(color.rgb, color.a * alpha);
}

// Fades glows out before the node's square edge would clip them.
fn room(q: vec2<f32>, size: vec2<f32>) -> f32 {
    let inner = size * 0.5 - abs(q);
    return clamp(min(inner.x, inner.y) / 5.0, 0.0, 1.0);
}

fn socket(q: vec2<f32>, scale: f32) -> vec4<f32> {
    let radius = m.geometry.x;
    let d = length(q) - radius;
    var color = vec4(0.0);
    let lip = length(q - vec2(0.0, 1.0)) - radius;
    color = over(color, vec4(0.95, 0.94, 0.91, 0.07 * coverage(lip, scale) * (1.0 - coverage(d, scale))));
    let inside = coverage(d, scale);
    if inside <= 0.0 {
        return color;
    }
    let focus = vec2(0.0, 0.2 * radius);
    let reach = 0.7 * length(vec2(radius, 1.2 * radius));
    let fill = mix(m.seat[0], m.seat[1], clamp(length(q - focus) / reach, 0.0, 1.0));
    var seat = vec4(fill.rgb * fill.a, fill.a);
    let shifted = length(q - vec2(0.0, 3.0)) - radius;
    seat = over(seat, vec4(0.0, 0.0, 0.0, 0.85 * (1.0 - soft_edge(shifted, 6.0))));
    return seat * inside + color * (1.0 - inside);
}

fn conic(q: vec2<f32>) -> vec4<f32> {
    let angle = atan2(q.x, -q.y) / TAU;
    let t = fract(angle - CONIC_START) * 4.0;
    let index = i32(floor(t));
    return mix(m.face[index % 4], m.face[(index + 1) % 4], fract(t));
}

// The cap face, premultiplied, before coverage.
fn face(q: vec2<f32>, scale: f32) -> vec4<f32> {
    let radius = m.geometry.y;
    let base = conic(q);
    var color = vec4(base.rgb, 1.0);
    let lathe = fract(length(q) / LATHE_PITCH) * LATHE_PITCH;
    let ring = coverage(lathe - 1.0, scale);
    color = over(color, vec4(1.0, 1.0, 1.0, m.params.y * ring));
    let spot_center = vec2(-0.2, -0.44) * radius;
    let spot = max(0.0, 1.0 - length(q - spot_center) / (0.974 * radius));
    color = over(color, with_alpha(m.hot_spot, spot));
    let below = coverage(length(q - vec2(0.0, 1.0)) - radius, scale);
    color = over(color, with_alpha(m.rim, 1.0 - below));
    let raised = length(q + vec2(0.0, 2.0)) - radius;
    color = over(color, vec4(0.0, 0.0, 0.0, 0.45 * (1.0 - soft_edge(raised, 3.0))));
    let bright = min(color.rgb * m.geometry.w, vec3(1.0));
    return vec4(bright, color.a);
}

fn cap(q: vec2<f32>, size: vec2<f32>, scale: f32, base: vec4<f32>) -> vec4<f32> {
    let radius = m.geometry.y;
    let c = q - vec2(0.0, m.geometry.z);
    let d = length(c) - radius;
    var color = base;
    let main_shadow = length(c - vec2(0.0, m.shadow.x)) - radius;
    color = over(color, vec4(0.0, 0.0, 0.0, m.shadow.z * soft_edge(main_shadow, m.shadow.y)));
    let contact = length(c - vec2(0.0, 2.0)) - radius;
    color = over(color, vec4(0.0, 0.0, 0.0, m.shadow.w * soft_edge(contact, 2.0)));
    // Round fade so the halo never shows the node's square edge.
    let reach = clamp((min(size.x, size.y) * 0.5 - length(q)) / 8.0, 0.0, 1.0);
    let halo = soft_edge(d, 18.0) * reach;
    color = over(color, vec4(m.ring.rgb, m.params.z * halo));
    let ring = coverage(d - m.extra.x, scale) * (1.0 - coverage(d, scale));
    color = over(color, with_alpha(m.ring, ring));
    let inside = coverage(d, scale);
    if inside > 0.0 {
        let surface = face(c, scale);
        color = surface * inside + color * (1.0 - inside);
    }
    return color;
}

fn lamp(q: vec2<f32>, size: vec2<f32>, scale: f32, base: vec4<f32>) -> vec4<f32> {
    if m.params.x < 0.0 {
        return base;
    }
    let radius = m.geometry.x;
    let center = vec2(radius - 5.0, 6.0 - radius);
    let d = length(q - center) - 3.0;
    var color = base;
    if m.params.x > 0.5 {
        let fade = room(q, size);
        color = over(color, with_alpha(m.led, 0.55 * fade * soft_edge(d, 12.0)));
        color = over(color, with_alpha(m.led, fade * soft_edge(d, 5.0)));
        return over(color, with_alpha(m.led, coverage(d, scale)));
    }
    let lip = length(q - center - vec2(0.0, 1.0)) - 3.0;
    color = over(color, vec4(0.95, 0.94, 0.91, 0.06 * coverage(lip, scale)));
    color = over(color, with_alpha(m.led, coverage(d, scale)));
    let shifted = length(q - center - vec2(0.0, 1.0)) - 3.0;
    return over(color, vec4(0.0, 0.0, 0.0, 0.8 * (1.0 - soft_edge(shifted, 1.0)) * coverage(d, scale)));
}

@fragment
fn fragment(in: UiVertexOutput) -> @location(0) vec4<f32> {
    let scale = max(m.params.w, 0.001);
    let size = in.size / scale;
    let q = in.uv * size - size * 0.5;
    var color = socket(q, scale);
    color = cap(q, size, scale, color);
    color = lamp(q, size, scale, color);
    return encode(color);
}
