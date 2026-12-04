// Full-frame bilinear fallback blit used when a DLSS encode call fails.
//
// Maps the entire rendered input texture (`resolutions.render`) across the
// full destination texture (`resolutions.upscaled`) so the current frame is
// properly framed before the next frame drops back to native resolution.
// Compiled directly for `rgba8unorm` (layer-only) and with the storage format
// substituted to `rgba16float` (whole-view HDR).

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var dst_tex: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn blit(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dst_size = textureDimensions(dst_tex);
    if (gid.x >= dst_size.x || gid.y >= dst_size.y) {
        return;
    }
    let uv = (vec2<f32>(gid.xy) + vec2<f32>(0.5)) / vec2<f32>(dst_size);
    let color = textureSampleLevel(src_tex, src_sampler, uv, 0.0);
    textureStore(dst_tex, vec2<i32>(gid.xy), color);
}
