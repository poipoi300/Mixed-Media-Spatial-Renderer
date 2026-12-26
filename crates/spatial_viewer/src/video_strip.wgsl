// One face of a video's control strip: the strip itself, its volume popup or
// the time shown while its timeline is dragged.
//
// A face is one quad, so none of its parts can fight another for depth or
// blend in the wrong order when it is seen from an angle. Two quads in the
// same place share it by pixel, as the Discover panel does: the solid one
// draws what the outline covers whole, and the edge one blends the rest.
//
// Positions and sizes are in strip-local pixels, x right and y up from the
// face's center. Colors are sRGB and are mixed there, like the HUD's.

#import spatial_hud::common::{segment_distance, to_linear}

#ifdef PREPASS_PIPELINE
#import bevy_pbr::prepass_io::{FragmentOutput, VertexOutput}
#ifdef MOTION_VECTOR_PREPASS
#import bevy_pbr::pbr_prepass_functions::calculate_motion_vector
#endif
#else
#import bevy_pbr::forward_io::VertexOutput
#endif

struct Icon {
    // Center, side, and cell of the atlas. Nothing is drawn with no side.
    place: vec4<f32>,
    ink: vec4<f32>,
    // The key behind it, and its opacity.
    key: vec4<f32>,
}

struct Label {
    // Left edge, center height and number of characters.
    place: vec4<f32>,
    ink: vec4<f32>,
    // Atlas cells, four bits each, first character lowest.
    characters: vec4<u32>,
}

struct Face {
    top: vec4<f32>,
    bottom: vec4<f32>,
    // Color of the outline, and how much of it shows.
    rim: vec4<f32>,
    groove: vec4<f32>,
    fill: vec4<f32>,
    knob: vec4<f32>,
    // Size of the face, thickness of the outline, radius of the keys.
    body: vec4<f32>,
    // Where the slider reads 0 and where it reads 1. The same point for none.
    slider: vec4<f32>,
    // Reading, half the groove's thickness, radius of the knob. Without a knob
    // there is no reading, and the groove is empty.
    reading: vec4<f32>,
    icons: array<Icon, 2>,
    labels: array<Label, 3>,
    // Margin of the quad around the face, side of an atlas cell, advance of a
    // character, and 1 for the edge quad.
    quad: vec4<f32>,
}

@group(#{MATERIAL_BIND_GROUP}) @binding(0) var<uniform> face: Face;
@group(#{MATERIAL_BIND_GROUP}) @binding(1) var atlas: texture_2d<f32>;
@group(#{MATERIAL_BIND_GROUP}) @binding(2) var atlas_sampler: sampler;

const ATLAS_CELLS: f32 = 16.0;
// Share of a pixel from which the outline covers it whole.
const WHOLE: f32 = 0.99;

// Share of a pixel inside the edge at signed distance `d`, however the face is
// turned.
fn inside(d: f32) -> f32 {
    let pixel = length(vec2(dpdx(d), dpdy(d)));
    return clamp(0.5 - d / max(pixel, 1e-5), 0.0, 1.0);
}

// Ink of an atlas cell at `at`, in 0..1 from the cell's upper left.
fn atlas_ink(cell: f32, at: vec2<f32>, dx: vec2<f32>, dy: vec2<f32>) -> f32 {
    let scale = vec2(1.0 / ATLAS_CELLS, 1.0);
    let uv = (vec2(cell, 0.0) + clamp(at, vec2(0.0), vec2(1.0))) * scale;
    let ink = textureSampleGrad(atlas, atlas_sampler, uv, dx * scale, dy * scale).r;
    let within = all(at >= vec2(0.0)) && all(at <= vec2(1.0));
    return select(0.0, ink, within);
}

fn face_color(uv: vec2<f32>) -> vec4<f32> {
    let size = face.body.xy;
    let p = (uv - 0.5) * vec2(1.0, -1.0) * (size + 2.0 * face.quad.x);
    let dx = dpdx(p) * vec2(1.0, -1.0);
    let dy = dpdy(p) * vec2(1.0, -1.0);

    // A pill, along whichever side is longer.
    let radius = min(size.x, size.y) * 0.5;
    let ends = size * 0.5 - radius;
    let outline = segment_distance(p, -ends, ends) - radius;
    var color = mix(face.top.rgb, face.bottom.rgb, clamp(0.5 - p.y / size.y, 0.0, 1.0));
    color = mix(color, face.rim.rgb, face.rim.a * inside(-(outline + face.body.z)));

    let along = face.slider.zw - face.slider.xy;
    let has_slider = select(0.0, 1.0, dot(along, along) > 0.0);
    let has_reading = has_slider * select(0.0, 1.0, face.reading.z > 0.0);
    let knob_at = face.slider.xy + along * face.reading.x;
    let groove = inside(segment_distance(p, face.slider.xy, face.slider.zw) - face.reading.y);
    let filled = inside(segment_distance(p, face.slider.xy, knob_at) - face.reading.y);
    let from_knob = distance(p, knob_at) - face.reading.z;
    color = mix(color, face.groove.rgb, has_slider * groove);
    color = mix(color, face.fill.rgb, has_reading * filled);
    color = mix(color, face.groove.rgb, has_reading * inside(from_knob - 2.0));
    color = mix(color, face.knob.rgb, has_reading * inside(from_knob));

    for (var i = 0; i < 2; i++) {
        let icon = face.icons[i];
        let shown = select(0.0, 1.0, icon.place.z > 0.0);
        let side = max(icon.place.z, 1.0);
        let from_center = p - icon.place.xy;
        color = mix(color, icon.key.rgb, shown * icon.key.a * inside(length(from_center) - face.body.w));
        let at = from_center * vec2(1.0, -1.0) / side + 0.5;
        let ink = atlas_ink(icon.place.w, at, dx / side, dy / side);
        color = mix(color, icon.ink.rgb, shown * icon.ink.a * ink);
    }

    let cell = face.quad.y;
    let advance = face.quad.z;
    for (var i = 0; i < 3; i++) {
        let label = face.labels[i];
        let x = p.x - label.place.x;
        let index = floor(x / advance);
        let shown = select(0.0, 1.0, index >= 0.0 && index < label.place.z);
        let place = u32(clamp(index, 0.0, 15.0));
        let character = (label.characters[place / 8u] >> ((place % 8u) * 4u)) & 15u;
        // Characters sit in the middle of square cells wider than they are.
        let from_center = vec2(x - (index + 0.5) * advance, label.place.y - p.y);
        let ink = atlas_ink(f32(character), from_center / cell + 0.5, dx / cell, dy / cell);
        color = mix(color, label.ink.rgb, shown * label.ink.a * ink);
    }

    let cover = inside(outline);
    let whole = cover >= WHOLE;
    if (whole == (face.quad.w > 0.5) || cover <= 0.0) {
        discard;
    }
    let shown = select(cover, 1.0, whole);
    return vec4(to_linear(color) * shown, shown);
}

#ifdef PREPASS_PIPELINE
#ifdef PREPASS_FRAGMENT
@fragment
fn fragment(in: VertexOutput) -> FragmentOutput {
    face_color(in.uv);
    var out: FragmentOutput;
#ifdef NORMAL_PREPASS
    out.normal = vec4<f32>(in.world_normal * 0.5 + vec3<f32>(0.5), 1.0);
#endif
#ifdef UNCLIPPED_DEPTH_ORTHO_EMULATION
    out.frag_depth = in.unclipped_depth;
#endif
#ifdef MOTION_VECTOR_PREPASS
    out.motion_vector = calculate_motion_vector(in.world_position, in.previous_world_position);
#endif
    return out;
}
#else
@fragment
fn fragment(in: VertexOutput) {
    face_color(in.uv);
}
#endif
#else
@fragment
fn fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    return face_color(in.uv);
}
#endif
