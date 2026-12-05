// Compact control: a rounded body with a vertical gradient, grain, inner
// shadow and edge lines, and an optional round knob (a toggle's knob or a
// lamp's hot core).
#import bevy_ui::ui_vertex_output::UiVertexOutput
#import spatial_hud::common::{coverage, encode, grain, over, soft_edge}

struct Control {
    fill_top: vec4<f32>,
    fill_bottom: vec4<f32>,
    top_line: vec4<f32>,
    bottom_line: vec4<f32>,
    knob_stops: array<vec4<f32>, 3>,
    knob_line: vec4<f32>,
    knob_glow: vec4<f32>,
    grain_tint: vec4<f32>,
    body: vec4<f32>,
    knob: vec4<f32>,
    params: vec4<f32>,
}

@group(1) @binding(0) var<uniform> m: Control;

fn with_alpha(color: vec4<f32>, alpha: f32) -> vec4<f32> {
    return vec4(color.rgb, color.a * alpha);
}

fn rounded_rect(p: vec2<f32>, center: vec2<f32>, half: vec2<f32>, radius: f32) -> f32 {
    let r = clamp(radius, 0.0, min(half.x, half.y));
    let q = abs(p - center) - half + vec2(r);
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// The body sinks by the press offset: its upper edge moves down.
fn body_frame(size: vec2<f32>) -> vec4<f32> {
    let press = m.body.y;
    let half = vec2(size.x, size.y - press) * 0.5;
    return vec4(half.x, press + half.y, half.x, half.y);
}

fn body_distance(p: vec2<f32>, frame: vec4<f32>) -> f32 {
    return rounded_rect(p, frame.xy, frame.zw, m.body.x);
}

// Body color before coverage, premultiplied.
fn body(p: vec2<f32>, frame: vec4<f32>, scale: f32) -> vec4<f32> {
    let top = frame.y - frame.w;
    let t = clamp((p.y - top) / max(frame.w * 2.0, 0.001), 0.0, 1.0);
    let fill = mix(m.fill_top, m.fill_bottom, t);
    var color = vec4(fill.rgb * fill.a, fill.a);
    if m.params.x > 0.0 {
        color = over(color, with_alpha(m.grain_tint, m.params.x * grain(p)));
    }
    if m.body.w > 0.0 {
        let shifted = body_distance(p - vec2(0.0, m.params.z), frame);
        color = over(color, vec4(0.0, 0.0, 0.0, m.body.w * (1.0 - soft_edge(shifted, m.body.z))));
    }
    let below = coverage(body_distance(p - vec2(0.0, 1.0), frame), scale);
    color = over(color, with_alpha(m.top_line, 1.0 - below));
    let above = coverage(body_distance(p + vec2(0.0, 1.0), frame), scale);
    return over(color, with_alpha(m.bottom_line, 1.0 - above));
}

fn knob_fill(p: vec2<f32>, center: vec2<f32>, radius: f32) -> vec4<f32> {
    if m.knob.z > 0.5 {
        let t = clamp(length(p - center) / max(radius, 0.001), 0.0, 1.0);
        if t < 0.45 {
            return mix(m.knob_stops[0], m.knob_stops[1], t / 0.45);
        }
        return mix(m.knob_stops[1], m.knob_stops[2], (t - 0.45) / 0.55);
    }
    let t = clamp((p.y - center.y + radius) / max(2.0 * radius, 0.001), 0.0, 1.0);
    return mix(m.knob_stops[0], m.knob_stops[2], t);
}

// Knob with its drop shadow, halo and upper highlight over `base`.
fn knob(p: vec2<f32>, frame: vec4<f32>, scale: f32, base: vec4<f32>) -> vec4<f32> {
    if m.knob.x < 0.0 {
        return base;
    }
    let radius = m.knob.y;
    let center = vec2(m.knob.x, frame.y);
    let d = length(p - center) - radius;
    var color = base;
    if m.knob.z < 0.5 {
        let shadow = length(p - center - vec2(0.0, 2.0)) - radius;
        color = over(color, vec4(0.0, 0.0, 0.0, 0.6 * soft_edge(shadow, 3.0)));
    }
    if m.knob.w > 0.0 {
        color = over(color, with_alpha(m.knob_glow, soft_edge(d, m.knob.w)));
    }
    let inside = coverage(d, scale);
    if inside <= 0.0 {
        return color;
    }
    let fill = knob_fill(p, center, radius);
    var face = vec4(fill.rgb * fill.a, fill.a);
    let below = coverage(length(p - center - vec2(0.0, 1.0)) - radius, scale);
    face = over(face, with_alpha(m.knob_line, 1.0 - below));
    return face * inside + color * (1.0 - inside);
}

@fragment
fn fragment(in: UiVertexOutput) -> @location(0) vec4<f32> {
    let scale = max(m.params.w, 0.001);
    let size = in.size / scale;
    let p = in.uv * size;
    let frame = body_frame(size);
    var color = vec4(0.0);
    let cover = coverage(body_distance(p, frame), scale);
    if cover > 0.0 {
        color = body(p, frame, scale) * cover;
    }
    color = knob(p, frame, scale, color);
    return encode(color * clamp(m.params.y, 0.0, 1.0));
}
