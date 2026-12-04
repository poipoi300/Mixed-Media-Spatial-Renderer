// Draws the merged motion field as colour, so it can be judged from a still.
//
// Motion vectors are invisible in a screenshot of the scene: the frame looks
// the same whether they are correct, wrong, or zero, and a wrong field only
// shows up as geometry lagging the camera in motion. Rendering the field
// itself makes it measurable.

@group(0) @binding(0) var motion: texture_2d<f32>;
struct Params {
    // Motion is a fraction of a UV unit per frame, far too small to see raw.
    gain: f32,
}
@group(0) @binding(1) var<uniform> params: Params;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
}

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> VertexOutput {
    var out: VertexOutput;
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    out.position = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    return out;
}

@fragment
fn fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    let v = textureLoad(motion, vec2<i32>(in.position.xy), 0).xy;
    // Mid-grey is zero motion, so sign is readable and a dead field is obvious.
    return vec4<f32>(0.5 + v * params.gain, 0.5, 1.0);
}
