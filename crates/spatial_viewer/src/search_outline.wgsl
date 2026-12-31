// Outlines around what a search found: a frame around each picture, or along
// the edges of a folder's cube, a fixed number of pixels wide at any distance.
//
// A line is the accent color between two dark edges, so it reads against both
// light and dark pictures.

#import bevy_pbr::{
    forward_io::Vertex,
    mesh_view_bindings::view,
    view_transformations::position_world_to_clip,
}
#ifdef TONEMAP_IN_SHADER
#import bevy_core_pipeline::tonemapping::tone_mapping
#endif

struct Settings {
    accent: vec4<f32>,
    edge: vec4<f32>,
    // The axis pictures turn around, or zero when they face the view plane.
    axis: vec3<f32>,
    // Pictures nearer the camera than this are cut away.
    cut_within: f32,
    // Pictures further away than this along any axis are not drawn; 0 for no
    // limit.
    bounds: f32,
    // How many times the usual width the lines are.
    weight: f32,
}

struct Outlined {
    center: vec3<f32>,
    // 1 for something to outline, 0 for an unused place.
    shown: f32,
    // Half the size, without a depth for a picture.
    half_size: vec3<f32>,
    is_cube: f32,
}

@group(#{MATERIAL_BIND_GROUP}) @binding(0) var<uniform> settings: Settings;
@group(#{MATERIAL_BIND_GROUP}) @binding(1) var<storage, read> outlined: array<Outlined>;

// The width of the accent and of each dark edge, in pixels of a view 720 tall.
const LINE: f32 = 1.5;
const EDGE: f32 = 0.75;
// A line is at most this much of half the picture's longer side, so a
// picture a few pixels wide is not lost in its own frame.
const LARGEST_SHARE: f32 = 0.35;
// Around pictures this few pixels from the middle to a side, lines cover much
// of what is beside them. They let as much of it through as this, so the
// pictures can still be told where all of them are outlined.
const SMALL: f32 = 2.0;
const NOT_SMALL: f32 = 8.0;
const LEAST_OPACITY: f32 = 0.5;
// Corner marks: how far they stand off the frame, in frame widths, and how
// long they are, as a share of the picture's shorter side and in pixels of a
// view 720 tall.
const MARK_GAP: f32 = 1.0;
const MARK_SHARE: f32 = 0.35;
const MARK_LONGEST: f32 = 26.0;

struct LineVertex {
    @builtin(position) position: vec4<f32>,
    // Across the line, in pixels, from 0 to `width`.
    @location(0) across: f32,
    @location(1) @interpolate(flat) width: f32,
    @location(2) @interpolate(flat) edge: f32,
    @location(3) @interpolate(flat) opacity: f32,
};

fn nothing() -> LineVertex {
    var out: LineVertex;
    out.position = vec4<f32>(0.0, 0.0, 2.0, 1.0);
    return out;
}

// `clip` a little nearer the camera, so a line lies on the pictures beside
// the one it goes around. Depth is reversed: larger is nearer.
fn lifted(clip: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(clip.xy, clip.z * 1.002, clip.w);
}

// See the attributes of `line_mesh` for what each vertex carries.
@vertex
fn vertex(vertex: Vertex) -> LineVertex {
    let it = outlined[u32(vertex.uv_b.x + 0.5)];
    let part = u32(vertex.uv_b.y + 0.5);
    if it.shown == 0.0 || (part == 2u) != (it.is_cube != 0.0) {
        return nothing();
    }
    let scale = max(view.viewport.w / 720.0, 1.0);
    let to_camera = view.world_position - it.center;
    let away = dot(-to_camera, -view.world_from_view[2].xyz);
    // World units that one pixel covers at the center.
    let pixel = 2.0 * max(away, 1e-4) / (view.clip_from_view[1][1] * view.viewport.w);
    let largest = max(it.half_size.x, max(it.half_size.y, it.half_size.z)) / pixel;
    let line = min(LINE * scale * settings.weight, max(largest * LARGEST_SHARE, 1.0));
    var out: LineVertex;
    out.edge = min(EDGE * scale, line * 0.5);
    out.width = line + 2.0 * out.edge;
    out.across = vertex.uv.x * out.width;
    out.opacity = mix(LEAST_OPACITY, 1.0, smoothstep(SMALL * scale, NOT_SMALL * scale, largest));

    if part == 2u {
        // An edge of the cube, from one end to the other.
        var start = position_world_to_clip(it.center + vertex.position * it.half_size);
        var stop = position_world_to_clip(it.center + vertex.normal * it.half_size);
        let near = 0.01;
        if start.w < near && stop.w < near {
            return nothing();
        }
        if start.w < near {
            start = mix(start, stop, (near - start.w) / (stop.w - start.w));
        } else if stop.w < near {
            stop = mix(stop, start, (near - stop.w) / (start.w - stop.w));
        }
        let half_view = view.viewport.zw * 0.5;
        let along = (stop.xy / stop.w - start.xy / start.w) * half_view;
        let direction = along / max(length(along), 1e-4);
        let aside = vec2<f32>(-direction.y, direction.x) * (out.across - out.width * 0.5);
        var end = select(start, stop, vertex.uv.y > 0.5);
        // Past its ends, to meet the edges it joins.
        let past = direction * out.width * (vertex.uv.y - 0.5);
        end = vec4<f32>(end.xy + (aside + past) / half_view * end.w, end.zw);
        out.position = lifted(end);
        return out;
    }

    let off = abs(to_camera);
    if away <= 0.0
        || dot(to_camera, to_camera) < settings.cut_within * settings.cut_within
        || (settings.bounds > 0.0 && max(off.x, max(off.y, off.z)) > settings.bounds) {
        return nothing();
    }
    var right = view.world_from_view[0].xyz;
    var up = view.world_from_view[1].xyz;
    if any(settings.axis != vec3<f32>(0.0)) {
        up = settings.axis;
        let across = cross(up, to_camera);
        if length(across) > 1e-6 {
            right = normalize(across);
        }
    }
    // Pixels out from the picture's corner, along each side.
    var out_by = vec2<f32>(out.across);
    if part == 1u {
        let gap = out.width * (1.0 + MARK_GAP);
        let shorter = 2.0 * min(it.half_size.x, it.half_size.y) / pixel;
        let mark = min(shorter * MARK_SHARE, MARK_LONGEST * scale);
        let along = gap + out.width - vertex.uv.y * (mark + gap + out.width);
        out_by = vec2<f32>(along, gap + out.across);
        if vertex.position.z > 0.5 {
            out_by = out_by.yx;
        }
    }
    // A picture turned away from the view is narrower on screen than it is.
    let forward = view.world_from_view[2].xyz;
    let foreshortened = max(
        vec2<f32>(length(right - forward * dot(right, forward)), length(up - forward * dot(up, forward))),
        vec2<f32>(0.1),
    );
    let reach = it.half_size.xy + out_by * pixel / foreshortened;
    let corner = vertex.position.xy * reach;
    out.position = lifted(position_world_to_clip(it.center + right * corner.x + up * corner.y));
    return out;
}

@fragment
fn fragment(in: LineVertex) -> @location(0) vec4<f32> {
    let from_side = min(in.across, in.width - in.across);
    let accent = clamp(from_side - in.edge + 0.5, 0.0, 1.0);
    let color = vec4<f32>(
        mix(settings.edge.rgb, settings.accent.rgb, accent),
        in.opacity * mix(settings.edge.a * clamp(from_side + 0.5, 0.0, 1.0), 1.0, accent),
    );
#ifdef TONEMAP_IN_SHADER
    return tone_mapping(color, view.color_grading);
#else
    return color;
#endif
}
