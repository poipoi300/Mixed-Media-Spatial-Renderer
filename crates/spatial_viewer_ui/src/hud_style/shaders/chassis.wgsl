// Chassis surface: chamfered, rounded body with a vertical gradient, grain,
// inner shadow, edge lines, optional speaker grille and chamfer glow.
#import bevy_ui::ui_vertex_output::UiVertexOutput
#import spatial_hud::common::{
    chamfer_segment, corner_shape_distance, coverage, grain, over, pick,
    soft_edge, encode,
}

struct Chassis {
    fill_top: vec4<f32>,
    fill_bottom: vec4<f32>,
    top_line: vec4<f32>,
    bottom_line: vec4<f32>,
    outline: vec4<f32>,
    radii: vec4<f32>,
    chamfers: vec4<f32>,
    shape: vec4<f32>,
    inset: vec4<f32>,
    grain_tint: vec4<f32>,
    grille_rect: vec4<f32>,
    grille: vec4<f32>,
    grille_recess: vec4<f32>,
    grille_rim: vec4<f32>,
    glow_start: vec4<f32>,
    glow_end: vec4<f32>,
    glow: vec4<f32>,
}

@group(1) @binding(0) var<uniform> m: Chassis;

fn shape_distance(p: vec2<f32>, size: vec2<f32>) -> f32 {
    return corner_shape_distance(p, size, m.radii, m.chamfers, m.shape.x);
}

fn with_alpha(color: vec4<f32>, alpha: f32) -> vec4<f32> {
    return vec4(color.rgb, color.a * alpha);
}

// Body color before coverage: gradient, grain, inner shadow and lines.
fn body(p: vec2<f32>, uv: vec2<f32>, size: vec2<f32>, scale: f32) -> vec4<f32> {
    let t = clamp(uv.y / max(m.shape.z, 0.001), 0.0, 1.0);
    let fill = mix(m.fill_top, m.fill_bottom, t);
    var color = vec4(fill.rgb * fill.a, fill.a);
    // Grain costs four hashes per pixel; skip it when the theme turns it off.
    if m.inset.w > 0.0 {
        color = over(color, with_alpha(m.grain_tint, m.inset.w * grain(p)));
    }
    if m.inset.z > 0.0 {
        let shifted = shape_distance(p - vec2(0.0, m.inset.x), size);
        color = over(color, vec4(0.0, 0.0, 0.0, m.inset.z * (1.0 - soft_edge(shifted, m.inset.y))));
    }
    let below = coverage(shape_distance(p - vec2(0.0, 1.0), size), scale);
    color = over(color, with_alpha(m.top_line, 1.0 - below));
    let above = coverage(shape_distance(p + vec2(0.0, 1.0), size), scale);
    color = over(color, with_alpha(m.bottom_line, 1.0 - above));
    let inner = coverage(shape_distance(p, size) + m.shape.y, scale);
    return over(color, with_alpha(m.outline, 1.0 - inner));
}

// Speaker grille: a dark hole with a faint lit lip below it on each cell.
fn grille(p: vec2<f32>, scale: f32) -> vec4<f32> {
    let rect = m.grille_rect;
    let local = p - rect.xy;
    if rect.z <= 0.0 || any(local < vec2(0.0)) || any(local > rect.zw) {
        return vec4(0.0);
    }
    let pitch = max(m.grille.x, 1.0);
    let radius = m.grille.y;
    let cell = floor(local / pitch) * pitch;
    let hole = distance(local, cell + vec2(0.5, 0.42) * pitch) - radius;
    let lip = distance(local, cell + vec2(0.5, 0.66) * pitch) - radius;
    let soft = max(radius * 0.45, 0.5 / scale);
    let u = local.x / rect.z;
    let fade = select(1.0, clamp(min(u, 1.0 - u) / m.grille.w, 0.0, 1.0), m.grille.w > 0.0);
    let strength = m.grille.z * fade;
    var color = vec4(0.0);
    color = over(color, with_alpha(m.grille_rim, strength * (1.0 - smoothstep(0.0, soft, lip))));
    return over(color, with_alpha(m.grille_recess, strength * (1.0 - smoothstep(0.0, soft, hole))));
}

// Accent line along each chamfered corner with a soft halo; returns
// premultiplied. `m.glow.x` holds a 4-bit corner bitmask in Corner order.
// The uniform's cuts are already fitted to the node, so each line follows
// the silhouette's cut even when a compact node clamps it.
fn chamfer_glow(p: vec2<f32>, size: vec2<f32>, scale: f32) -> vec4<f32> {
    let mask = u32(max(m.glow.x, 0.0));
    if mask == 0u {
        return vec4(0.0);
    }
    var color = vec4(0.0);
    for (var corner: i32 = 0; corner < 4; corner = corner + 1) {
        if (mask & (1u << u32(corner))) == 0u {
            continue;
        }
        let cut = pick(m.chamfers, corner);
        if cut <= 0.0 {
            continue;
        }
        let segment = chamfer_segment(p, size, corner, cut);
        let t = segment.y;
        let envelope = clamp(t / 0.32, 0.0, 1.0) * clamp((1.0 - t) / 0.32, 0.0, 1.0);
        let tint = mix(m.glow_start, m.glow_end, smoothstep(0.32, 0.68, t));
        let edge = segment.x - m.glow.y * 0.5;
        color = over(color, with_alpha(m.glow_start, m.glow.w * envelope * soft_edge(edge, m.glow.z)));
        color = over(color, with_alpha(tint, envelope * coverage(edge, scale)));
    }
    return color;
}

@fragment
fn fragment(in: UiVertexOutput) -> @location(0) vec4<f32> {
    let scale = max(m.shape.w, 0.001);
    let size = in.size / scale;
    let p = in.uv * size;
    let d = shape_distance(p, size);
    var color = vec4(0.0);
    let cover = coverage(d, scale);
    if cover > 0.0 {
        var surface = body(p, in.uv, size, scale);
        let holes = grille(p, scale);
        surface = vec4(holes.rgb + surface.rgb * (1.0 - holes.a), holes.a + surface.a * (1.0 - holes.a));
        color = surface * cover;
    }
    let glow = chamfer_glow(p, size, scale);
    color = glow + color * (1.0 - glow.a);
    return encode(color);
}
