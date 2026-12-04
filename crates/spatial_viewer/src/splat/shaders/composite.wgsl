// Composites the resolved splat image into the scene's render target.
//
// The splat passes produce colour and depth in their own storage textures.
// This draws them as a fullscreen triangle over the 3D scene, writing
// `frag_depth` from the splat depth so the result depth-tests against
// everything the normal pipeline drew -- the point cloud, the axis gizmo,
// selection highlights. Compositing this way rather than writing the render
// target directly from a compute pass is what keeps those interactions
// correct without duplicating their draws.

@group(0) @binding(0) var splat_color: texture_2d<f32>;
@group(0) @binding(1) var splat_depth: texture_2d<f32>;
#ifdef WRITE_MOTION_VECTORS
// The resolve pass's motion, in PIXELS at render resolution, pointing
// BACKWARDS in time. Converted below into the convention Bevy's prepass uses,
// because under view upscaling both end up in the same texture.
@group(0) @binding(3) var splat_motion: texture_2d<f32>;
#endif

struct FullscreenVertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

/// Fullscreen triangle from the vertex index alone; no vertex buffer.
///
/// A triangle rather than a quad: two triangles meeting on the diagonal make
/// the GPU shade that seam twice, and the oversized single triangle is clipped
/// for free.
@vertex
fn vertex(@builtin(vertex_index) index: u32) -> FullscreenVertexOutput {
    var out: FullscreenVertexOutput;
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    out.uv = uv;
    out.position = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    return out;
}

struct FragmentOutput {
    @location(0) color: vec4<f32>,
#ifdef WRITE_MOTION_VECTORS
    // Merged into the prepass motion texture, which already holds the MESHES'
    // motion. The pipeline binds this target with `LoadOp::Load` and no
    // blending, so writing here replaces the mesh vector on exactly the pixels
    // a splat owns and leaves every other pixel as the prepass wrote it.
    @location(1) motion: vec2<f32>,
#endif
    @builtin(frag_depth) depth: f32,
}

struct CompositeUniforms {
    /// Retained so the bind group layout is unchanged; the depth conversion
    /// that needed these now happens once, in the resolve pass.
    near_plane: f32,
    far_plane: f32,
    /// Colour texels per output pixel, on each axis.
    ///
    /// Normally (1, 1). Below 1 on a transition frame when layer-only or
    /// whole-view DLSS changed resolution before the render target caught up,
    /// so the composite still maps the current frame's colour cleanly across
    /// the viewport instead of clipping or reading an unwritten texture.
    color_scale: vec2<f32>,
    /// Depth texels per output pixel, on each axis.
    ///
    /// Exactly (1, 1) normally. Under layer-only DLSS the colour texture is
    /// the UPSCALED output while depth stays at render resolution -- DLSS
    /// upscales colour only -- so a depth lookup has to be scaled down to
    /// match. Without this the depth read would walk off the edge of the depth
    /// texture and clamp, putting the whole right and bottom of the image at
    /// one depth.
    depth_scale: vec2<f32>,
}
@group(0) @binding(2) var<uniform> composite: CompositeUniforms;

@fragment
fn fragment(in: FullscreenVertexOutput) -> FragmentOutput {
    let color_limit = vec2<i32>(textureDimensions(splat_color)) - vec2<i32>(1);
    let color_coords = clamp(
        vec2<i32>(in.position.xy * composite.color_scale),
        vec2<i32>(0),
        color_limit,
    );
    let color = textureLoad(splat_color, color_coords, 0);
    // Nearest depth texel under this colour texel. Nearest rather than
    // interpolated: averaging depth across a silhouette invents a value on
    // neither surface, and this depth decides the test against real geometry.
    let depth_limit = vec2<i32>(textureDimensions(splat_depth)) - vec2<i32>(1);
    let depth_coords = clamp(
        vec2<i32>(in.position.xy * composite.depth_scale),
        vec2<i32>(0),
        depth_limit,
    );

    var out: FragmentOutput;
    if (color.a <= 0.0) {
#ifdef WRITE_MOTION_VECTORS
        // No splat here, so this pixel shows either a mesh or the background.
        //
        // A mesh already wrote its own motion in the prepass and must keep it.
        // The background wrote NOTHING -- the prepass texture is cleared to
        // zero -- yet it moves with the camera, and the resolve pass has
        // computed exactly that motion for this pixel (see
        // `store_background_motion` in splat.wgsl).
        //
        // The depth test tells the two apart. Depth 0 is the cleared value of
        // Bevy's reverse-Z buffer, so under `GreaterEqual` this fragment
        // passes only where nothing was drawn, and fails against every mesh.
        // Colour is transparent black, which premultiplied blending leaves
        // untouched; only the motion lands.
        //
        // Discarding here instead left every background pixel stationary while
        // the camera turned, which is what made DLSS trail moving objects.
        out.color = vec4<f32>(0.0);
        out.depth = 0.0;
        let background_motion_pixels = textureLoad(splat_motion, depth_coords, 0).xy;
        let background_render_size = vec2<f32>(textureDimensions(splat_motion));
        out.motion = motion_pixels_to_prepass(background_motion_pixels, background_render_size);
        return out;
#else
        // No splat here, and nothing reads motion on this path, so there is
        // nothing to write: premultiplied alpha 0 adds no colour, and the far
        // depth would lose the test anyway.
        discard;
#endif
    }

    // The resolve pass ALREADY ran the view distance through the camera's own
    // projection matrix, so this texture holds device depth in exactly the
    // convention Bevy's depth buffer uses. It is written through unchanged.
    //
    // Converting again here -- treating this value as a linear 0..1 distance
    // and re-projecting it -- is the bug that made billboards vanish at middle
    // distance. It compressed depth toward the far plane, so at 10 world units
    // a splat wrote 0.0025 where the geometry in front of it held 0.0100 and
    // won the reverse-Z test. The crossover sat near 20 units, which is why
    // images reappeared further out: past it the double conversion overshoots
    // and the splat wins against geometry it should lose to.
    out.depth = clamp(textureLoad(splat_depth, depth_coords, 0).r, 0.0, 1.0);

    // Premultiplied by coverage: a pixel only partly covered by splats blends
    // with the scene behind it (`src.rgb + dst.rgb * (1 - src.a)`). Keeping
    // `color.a` as the source alpha preserves accurate blending on partially
    // covered edges without darkening them; under `PREMULTIPLIED_ALPHA_BLENDING`
    // against an opaque destination (`dst.a == 1.0`), the written destination
    // alpha stays `color.a + 1.0 * (1.0 - color.a) == 1.0`.
    out.color = vec4<f32>(color.rgb * color.a, color.a);

#ifdef WRITE_MOTION_VECTORS
    // Convert our motion into the prepass's convention, because both now live
    // in one texture and the upscaler applies a single scale to all of it.
    //
    //   ours:    pixels at render resolution, (previous - current)
    //   prepass: UV units of the render viewport, (current - previous),
    //            with y flipped because V grows downward while clip y grows up
    //
    // So: divide by the render size to reach UV, negate to flip the time
    // direction, and negate y once more for the axis -- which leaves x negated
    // and y unchanged.
    let motion_pixels = textureLoad(splat_motion, depth_coords, 0).xy;
    let render_size = vec2<f32>(textureDimensions(splat_motion));
    out.motion = motion_pixels_to_prepass(motion_pixels, render_size);
#endif
    return out;
}

#ifdef WRITE_MOTION_VECTORS
/// Converts the resolve pass's motion into the prepass's convention.
///
/// Stated once because two branches write it -- covered pixels and the
/// background -- and a conversion that drifted between them would put the
/// background and the splats in different units in the one texture the
/// upscaler reads.
fn motion_pixels_to_prepass(motion_pixels: vec2<f32>, render_size: vec2<f32>) -> vec2<f32> {
    return motion_pixels / render_size * vec2<f32>(-1.0, -1.0);
}
#endif
