// The stochastic Gaussian point splatting passes.
//
// Technique from Rijsdijk et al., "Gaussian Point Splatting", ACM ToG 45(4),
// 2026 (github.com/JorisAR/gaussian-point-splatting). Four entry points run in
// sequence each frame:
//
//   clear        fill the u64 image buffer with "empty"
//   preprocess   project each billboard's gaussians, draw a Poisson point
//                count, and claim work-list slots with an atomic bump
//   splat        one thread per point: sample, reject, atomicMin
//   resolve      average the samples into the output texture
//
// The reference has a fifth pass, a prefix sum that distributes the work list.
// It is omitted deliberately: implemented as a single workgroup it measured as
// the ENTIRE frame cost (21 fps of a 237 fps budget, ~232k workgroup barriers
// running on one SM), and an atomic bump in `preprocess` gives every gaussian
// a disjoint slot range in parallel with no barriers at all. The work list
// does not need to be ordered, because the splat pass reads each entry
// independently.
//
// The design point is that no sorting happens anywhere. Depth lives in the
// high 28 bits of each u64 pixel, so a single `atomicMin` resolves visibility
// across every gaussian in the scene at once.
//
// `common.wgsl` is prepended to this file at pipeline build time (see
// pipeline.rs) rather than imported: Bevy's `#import` machinery is tied to its
// own asset pipeline, and these shaders are compiled directly against wgpu.

// ---------------------------------------------------------------------------
// Bindings
// ---------------------------------------------------------------------------

/// One resident image: where its gaussians live and how it sits in the world.
struct BillboardInstance {
    /// Object-to-world transform of the billboard quad, row-major.
    transform: mat4x4<f32>,
    /// First gaussian slot in the shared buffer.
    gaussian_offset: u32,
    /// How many of this image's gaussians to splat this frame. The file is
    /// ordered so that any prefix covers the whole image, so this is the level
    /// of detail knob -- see lod.rs.
    gaussian_count: u32,
    /// Aspect correction: the quad is square, the image usually is not.
    /// Normalized gaussian coordinates are scaled by this to sit inside the
    /// quad without stretching.
    extent: vec2<f32>,
}

struct SplatUniforms {
    view: mat4x4<f32>,
    view_projection: mat4x4<f32>,
    /// Clip-from-view matrix, used by the resolve pass to convert a linear
    /// view distance into whatever depth convention the scene's depth buffer
    /// uses. Deriving that with a hardcoded reverse-Z formula would bake in an
    /// assumption about the projection; running the real matrix cannot.
    projection: mat4x4<f32>,
    /// Supersampled buffer dimensions (render size * supersampling_factor).
    buffer_size: vec2<u32>,
    /// Final output dimensions.
    output_size: vec2<u32>,
    near_plane: f32,
    far_plane: f32,
    /// Advanced every frame so the stochastic pattern does not stand still.
    frame: u32,
    billboard_count: u32,
    supersampling_factor: u32,
    /// Number of independent sample sets averaged per pixel.
    pass_count: u32,
    /// Ceiling on points from one gaussian, so a huge near billboard cannot
    /// stall the frame.
    max_points_per_gaussian: u32,
    /// Capacity of the work list; the scan clamps to this.
    max_points: u32,
    /// Width, in workgroups, of the 2D dispatch grid.
    ///
    /// A dispatch beyond 65535 workgroups in one dimension is rejected by the
    /// API, so the host spreads large passes across this many columns and the
    /// 1D passes recover their flat index with `flat_index`.
    dispatch_grid_width: u32,
    /// Non-zero selects the paper's opacity-corrected sampler, in which
    /// opacity is the probability that a point is splatted at all.
    ///
    /// Correct for semi-transparent 3D gaussians. Wrong for the flat opaque
    /// images this viewer draws, whose encoder fitted a weighted average where
    /// opacity is a blending weight -- there, gating each point on opacity
    /// speckles the frame with pixels no sample ever reached.
    unbiased_sampling: u32,
    /// Multiplier on every gaussian's expected point count.
    ///
    /// The estimator is unbiased at 1.0. Raising it oversamples: strictly
    /// redundant in expectation, but it is what closes the Poisson holes that
    /// would otherwise let an occluded billboard show through a nearer one.
    ///
    /// Field order here is the ABI against `SplatUniforms` in pipeline.rs --
    /// appending this in a different position on one side made `max_points`
    /// read the density and silently drop every point.
    point_density: f32,
    /// Highest gaussian slot any resident instance reaches.
    ///
    /// The preprocess dispatch is rounded up to a whole workgroup, so the tail
    /// invocations must be told where the resident set ends. This used to be
    /// `arrayLength` of a per-gaussian buffer -- the full CAPACITY, a far
    /// weaker bound that only worked because the per-billboard check caught
    /// the rest afterwards. Stating the real extent lets a tail invocation
    /// exit on its first comparison instead of running a binary search over
    /// the instance list first.
    ///
    /// Occupies the slot that was explicit padding before it, so the block
    /// size is unchanged.
    gaussian_extent: u32,
    /// Previous frame's view-projection, for reprojecting the history buffer.
    previous_view_projection: mat4x4<f32>,
    /// Inverse of this frame's view-projection, to recover a pixel's world
    /// position from its depth.
    inverse_view_projection: mat4x4<f32>,
    /// Weight given to the reprojected history, 0 disables accumulation.
    ///
    /// Stochastic splatting resolves a NOISY estimate: each frame draws an
    /// independent point set, so a pixel's colour flickers between frames even
    /// with a still camera. Averaging across frames is what removes that, and
    /// it is the reason the reference can afford so few samples per frame.
    history_blend: f32,
    /// How far the interior-hole fill searches for cover, in output pixels.
    ///
    /// 0 disables the fill entirely, which is the A/B baseline. Occupies a
    /// slot that was tail padding, so the block size is unchanged.
    fill_radius: i32,
    /// This frame's sub-pixel camera jitter, in output pixels.
    jitter_pixels: vec2<f32>,
    /// This frame's view-projection with the jitter removed.
    ///
    /// Motion vectors are expressed in unjittered screen space: the upscaler
    /// is told the jitter separately, so folding it into the motion too would
    /// apply it twice and the image would shimmer at the jitter's period.
    unjittered_view_projection: mat4x4<f32>,
    /// Last frame's unjittered view-projection, the other half of the motion
    /// vector derivation.
    previous_unjittered_view_projection: mat4x4<f32>,
}

@group(0) @binding(0) var<uniform> uniforms: SplatUniforms;
@group(0) @binding(1) var<storage, read> gaussian_words: array<u32>;
@group(0) @binding(2) var<storage, read> billboards: array<BillboardInstance>;
/// Flat work list: for each point, which gaussian produced it.
@group(0) @binding(3) var<storage, read_write> work_list: array<u32>;
/// [0] = points claimed, [1] = visible gaussians, [2] = this frame's unthinned
/// demand, [3] = last frame's, carried across by `clear`.
@group(0) @binding(4) var<storage, read_write> counters: array<atomic<u32>>;
/// The 64-bit depth+colour image, one entry per supersampled pixel per pass.
@group(0) @binding(5) var<storage, read_write> image_buffer: array<atomic<u64>>;

// Two buffers used to live here: `point_counts` (one u32 per gaussian) and
// `visible_gaussians` (likewise). Both were left over from the prefix-sum
// pass, which consumed them; once `preprocess` started claiming work-list
// slots with an atomic bump, nothing read either one again.
//
// They were not free. Each was sized at the full gaussian capacity, so at the
// 96M default they held 366 MiB EACH -- 732 MiB of VRAM written every frame
// and never read, in a renderer whose entire premise is fitting more images
// into that VRAM. The per-frame visible count they were said to provide comes
// from `counters[1]`, which is four bytes.

// The resolve pass writes colour and depth for the composite step.
@group(1) @binding(0) var color_output: texture_storage_2d<rgba8unorm, write>;
@group(1) @binding(1) var depth_output: texture_storage_2d<r32float, write>;
/// Last frame's resolved colour, sampled by reprojection. Read-only here; the
/// host swaps this with `color_output` every frame so neither is read and
/// written in the same pass.
@group(1) @binding(2) var color_history: texture_2d<f32>;
@group(1) @binding(3) var depth_history: texture_2d<f32>;
/// Screen-space motion in output pixels: where this pixel's surface point sat
/// last frame, minus where it sits now. Written for an external upscaler --
/// nothing in this shader reads it back.
@group(1) @binding(4) var motion_output: texture_storage_2d<rg32float, write>;

const WORKGROUP_SIZE: u32 = 256u;

/// Relative depth agreement required to reuse a history sample.
///
/// Compared relatively rather than absolutely because device depth is
/// non-linear: a fixed epsilon that is strict near the camera is meaningless
/// far from it.
const HISTORY_DEPTH_TOLERANCE: f32 = 0.01;

/// How many sample standard deviations the history may stray from this frame's
/// mean before it is clamped back.
///
/// Sets the trade between smearing and noise: smaller reacts faster and keeps
/// less history, larger averages more frames but trails further behind motion.
/// One deviation is tight enough to stop the trail being visible while still
/// leaving a still pixel free to accumulate, because a still pixel's mean
/// barely moves between frames.
const HISTORY_CLAMP_DEVIATIONS: f32 = 1.0;

/// Floor on the clamp half-width, in colour units.
///
/// The clamp bounds history to the sample mean plus or minus a multiple of the
/// sample DEVIATION, which self-scales beautifully until the deviation reaches
/// zero. Colour is packed into 8 bits, so a flat region whose gaussians all
/// quantise to the same value has a sample deviation of EXACTLY zero: the
/// window closes completely and history is pinned to the current frame,
/// disabling temporal accumulation precisely where it is needed most.
///
/// Dark regions hit this first, because 8-bit quantisation is coarsest
/// relative to the signal there -- which is why the fizzle was reported "mostly
/// in black or almost black regions". Two 8-bit quanta is the smallest window
/// that cannot be closed by quantisation alone, and it is far below the level
/// at which a real colour change would be suppressed.
const HISTORY_CLAMP_FLOOR: f32 = 2.0 / 255.0;



/// `thin_permille` value meaning "splat every point".
const THIN_PERMILLE_MAX: u32 = 1000u;

/// Fraction of each gaussian's points to splat, given last frame's demand.
///
/// Returns per-mille so the arithmetic stays in integers. Aimed at 90% of the
/// list rather than 100% because the demand is one frame stale: if it rises
/// between frames, targeting the full list would overflow and fall back to the
/// unfair first-come drop this exists to avoid.
///
/// Below capacity this returns MAX, so an undersubscribed frame is never
/// thinned -- and a zero demand (the first frame, or a caller that never
/// populated the counter) reads as "no thinning" rather than "splat nothing".
fn thin_permille(demand: u32, capacity: u32) -> u32 {
    if (demand <= capacity || capacity == 0u) {
        return THIN_PERMILLE_MAX;
    }
    return min(capacity / max(demand / 900u, 1u), THIN_PERMILLE_MAX);
}

/// Flattens a 2D dispatch id back into the linear index the 1D passes want.
///
/// Dispatches beyond 65535 workgroups in one dimension are rejected by the
/// API, so the host spreads them across `dispatch_grid_width` columns.
fn flat_index(gid: vec3<u32>) -> u32 {
    return gid.y * (uniforms.dispatch_grid_width * WORKGROUP_SIZE) + gid.x;
}

// ---------------------------------------------------------------------------
// clear
// ---------------------------------------------------------------------------

@compute @workgroup_size(WORKGROUP_SIZE)
fn clear(@builtin(global_invocation_id) gid: vec3<u32>) {
    let index = flat_index(gid);
    let total = uniforms.buffer_size.x * uniforms.buffer_size.y * uniforms.pass_count;
    if (index >= total) {
        return;
    }
    atomicStore(&image_buffer[index], empty_pixel());
    // One invocation resets the counters the passes accumulate into.
    if (index == 0u) {
        // Carry the demand forward before clearing it. `counters[3]` is the
        // only value that survives a frame, and it is what `preprocess` reads
        // to decide how hard to thin -- so the feedback loop lives entirely on
        // the GPU.
        //
        // An earlier version shipped this number to the host and back instead.
        // That was both slower and WRONG: `map_async` was issued while the
        // render graph was still recording, so the copy destination was in the
        // mapping-pending state when the same submission referenced it, and
        // wgpu rejected the submit outright.
        atomicStore(&counters[3], atomicLoad(&counters[2]));
        atomicStore(&counters[0], 0u);
        atomicStore(&counters[1], 0u);
        atomicStore(&counters[2], 0u);
    }
}

// ---------------------------------------------------------------------------
// Projection
// ---------------------------------------------------------------------------

/// A gaussian projected into screen space, ready to sample from.
struct ProjectedGaussian {
    /// Centre in supersampled pixel coordinates.
    pixel_mean: vec2<f32>,
    /// 2D covariance as (xx, xy, yy).
    cov2d: vec3<f32>,
    /// Inverse covariance, for the Mahalanobis weight.
    conic: vec3<f32>,
    determinant: f32,
    view_z: f32,
    color: vec3<f32>,
    opacity: f32,
    min_bounds: vec2<i32>,
    max_bounds: vec2<i32>,
    /// The gaussian's centre in normalized image coordinates, and the two
    /// projected screen-space axes of its ellipse.
    ///
    /// Kept alongside the covariance so a sample can be expressed in BOTH
    /// spaces from one pair of normals: the screen offset decides which pixel
    /// it lands on, the image-space position decides whether it is inside the
    /// picture at all. Without the second, a gaussian near the border scatters
    /// samples up to 3 sigma past the quad -- measured at 9.1% of a real
    /// sidecar's gaussians reaching as far as 62 px beyond it -- which is what
    /// frayed the billboard edges instead of leaving them straight.
    image_mean: vec2<f32>,
    screen_u: vec2<f32>,
    screen_v: vec2<f32>,
    /// Standard deviation along each local axis, in normalized image units.
    image_scale: vec2<f32>,
    rotation: f32,
    valid: bool,
}

fn invalid_projection() -> ProjectedGaussian {
    var p: ProjectedGaussian;
    p.valid = false;
    return p;
}

/// Projects one gaussian of one billboard into screen space.
///
/// The gaussian is a 2D ellipse living on the billboard's plane. Its world
/// position and its two axes are transformed by the billboard transform, then
/// the axes are projected to screen space to build the 2D covariance directly
/// -- there is no 3D covariance to flatten, which is what makes this cheaper
/// than general 3D gaussian splatting.
fn project_gaussian(billboard: BillboardInstance, local_index: u32) -> ProjectedGaussian {
    let g = load_gaussian(billboard.gaussian_offset + local_index);

    if (g.opacity <= 0.0) {
        return invalid_projection();
    }

    // Normalized image space (0..1, y down) to quad-local space (-0.5..0.5,
    // y up), then scaled by the extent so a portrait image is not stretched
    // across a square quad.
    let local_center = vec3<f32>(
        (g.mean.x - 0.5) * billboard.extent.x,
        (0.5 - g.mean.y) * billboard.extent.y,
        0.0,
    );
    let world_center = (billboard.transform * vec4<f32>(local_center, 1.0)).xyz;

    let view_center = (uniforms.view * vec4<f32>(world_center, 1.0)).xyz;
    let view_z = view_center.z;
    // Behind or too close to the camera: the projection is meaningless there
    // and would place the gaussian at a wild screen position.
    if (-view_z <= uniforms.near_plane) {
        return invalid_projection();
    }

    let clip = uniforms.view_projection * vec4<f32>(world_center, 1.0);
    if (clip.w <= 0.0) {
        return invalid_projection();
    }
    let ndc = clip.xyz / clip.w;
    if (ndc.z < -1.0 || ndc.z > 1.0) {
        return invalid_projection();
    }

    let buffer_size = vec2<f32>(uniforms.buffer_size);
    // NDC y is up, texture y is down.
    let pixel_mean = vec2<f32>(
        (ndc.x * 0.5 + 0.5) * buffer_size.x,
        (0.5 - ndc.y * 0.5) * buffer_size.y,
    );

    // The gaussian's local axes, rotated in the image plane and scaled. These
    // are world-space vectors along the ellipse's principal axes.
    let cos_r = cos(g.rotation);
    let sin_r = sin(g.rotation);
    let axis_u_local = vec3<f32>(cos_r * billboard.extent.x, -sin_r * billboard.extent.y, 0.0) * g.scale.x;
    let axis_v_local = vec3<f32>(sin_r * billboard.extent.x, cos_r * billboard.extent.y, 0.0) * g.scale.y;

    // Only the rotation/scale part of the transform applies to a direction.
    let axis_u_world = (billboard.transform * vec4<f32>(axis_u_local, 0.0)).xyz;
    let axis_v_world = (billboard.transform * vec4<f32>(axis_v_local, 0.0)).xyz;

    // Project each axis to screen space by finite difference around the
    // centre. This captures perspective foreshortening, which is what makes a
    // billboard seen edge-on splat as a thin ellipse rather than a circle.
    let screen_u = project_offset(world_center, axis_u_world, pixel_mean);
    let screen_v = project_offset(world_center, axis_v_world, pixel_mean);

    // Covariance of the ellipse spanned by the two screen-space axes:
    // J * J^T where J has the axes as columns.
    var cov2d = vec3<f32>(
        screen_u.x * screen_u.x + screen_v.x * screen_v.x,
        screen_u.x * screen_u.y + screen_v.x * screen_v.y,
        screen_u.y * screen_u.y + screen_v.y * screen_v.y,
    );

    // Low-pass filter (reference: cov2d += 0.3 * ss^2 on the diagonal). Keeps
    // a sub-pixel gaussian from collapsing to a degenerate spike that aliases.
    let dilation = 0.3 * f32(uniforms.supersampling_factor * uniforms.supersampling_factor);
    cov2d.x = cov2d.x + dilation;
    cov2d.z = cov2d.z + dilation;

    let determinant = cov2d.x * cov2d.z - cov2d.y * cov2d.y;
    if (determinant <= 0.0) {
        return invalid_projection();
    }

    var p: ProjectedGaussian;
    p.pixel_mean = pixel_mean;
    p.image_mean = g.mean;
    p.screen_u = screen_u;
    p.screen_v = screen_v;
    p.image_scale = g.scale;
    p.rotation = g.rotation;
    p.cov2d = cov2d;
    let inv_det = 1.0 / determinant;
    p.conic = vec3<f32>(cov2d.z * inv_det, -cov2d.y * inv_det, cov2d.x * inv_det);
    p.determinant = determinant;
    p.view_z = view_z;
    p.color = g.color;
    p.opacity = clamp(g.opacity, 0.0, 1.0);

    // 3-sigma axis-aligned bounds, clamped to the buffer.
    let extent = vec2<f32>(
        ceil(GAUSSIAN_TRUNCATION_STD * sqrt(cov2d.x)),
        ceil(GAUSSIAN_TRUNCATION_STD * sqrt(cov2d.z)),
    );
    let min_f = pixel_mean - extent;
    let max_f = pixel_mean + extent;
    let size_i = vec2<i32>(uniforms.buffer_size);
    if (max_f.x < 0.0 || max_f.y < 0.0 || min_f.x >= f32(size_i.x) || min_f.y >= f32(size_i.y)) {
        return invalid_projection();
    }
    p.min_bounds = max(vec2<i32>(floor(min_f)), vec2<i32>(0, 0));
    p.max_bounds = min(vec2<i32>(ceil(max_f)), size_i);
    p.valid = p.min_bounds.x < p.max_bounds.x && p.min_bounds.y < p.max_bounds.y;
    return p;
}

/// Screen-space displacement produced by a world-space offset from `origin`.
fn project_offset(origin: vec3<f32>, offset: vec3<f32>, origin_pixel: vec2<f32>) -> vec2<f32> {
    let clip = uniforms.view_projection * vec4<f32>(origin + offset, 1.0);
    if (clip.w <= 0.0) {
        return vec2<f32>(0.0, 0.0);
    }
    let ndc = clip.xyz / clip.w;
    let buffer_size = vec2<f32>(uniforms.buffer_size);
    let pixel = vec2<f32>(
        (ndc.x * 0.5 + 0.5) * buffer_size.x,
        (0.5 - ndc.y * 0.5) * buffer_size.y,
    );
    return pixel - origin_pixel;
}

// ---------------------------------------------------------------------------
// preprocess
// ---------------------------------------------------------------------------

/// Locates gaussian `gaussian_index` within the billboard list.
///
/// Gaussians from all billboards form one flat index space so the pass can be
/// a single 1D dispatch. Binary search over the running offsets recovers which
/// billboard a given index belongs to.
fn find_billboard(gaussian_index: u32) -> u32 {
    var low = 0u;
    var high = uniforms.billboard_count;
    // Invariant: the answer is in [low, high). Each step halves the range.
    while (low + 1u < high) {
        let mid = (low + high) / 2u;
        if (billboards[mid].gaussian_offset <= gaussian_index) {
            low = mid;
        } else {
            high = mid;
        }
    }
    return low;
}

@compute @workgroup_size(WORKGROUP_SIZE)
fn preprocess(@builtin(global_invocation_id) gid: vec3<u32>) {
    let index = flat_index(gid);
    if (index >= uniforms.gaussian_extent) {
        return;
    }

    if (uniforms.billboard_count == 0u) {
        return;
    }
    let billboard_index = find_billboard(index);
    let billboard = billboards[billboard_index];
    let local_index = index - billboard.gaussian_offset;
    if (local_index >= billboard.gaussian_count) {
        return;
    }

    let projected = project_gaussian(billboard, local_index);
    if (!projected.valid) {
        return;
    }

    // Expected number of samples this gaussian is worth. The dilogarithm
    // factor is what makes the estimator unbiased under the corrected
    // sampling: with naive sampling it would be a plain `opacity` factor.
    // Unbiased: the dilogarithm is the expected point count under the
    // corrected sampler. Biased: opacity scales the count directly, because
    // every point will land (reference `use_unbiased_2d_splatting`).
    let opacity_term = select(
        projected.opacity,
        dilog(projected.opacity),
        uniforms.unbiased_sampling != 0u,
    );
    let importance = TWO_PI * sqrt(projected.determinant)
        * opacity_term * uniforms.point_density;
    if (!(importance > 0.0)) {
        return;
    }

    var seed = make_seed(index, uniforms.frame);
    var count = poisson(&seed, importance);

    // Points are shared across supersamples: at ss=2 each output pixel has 4
    // buffer pixels, so the same visual quality needs a quarter of the points
    // per buffer pixel. Stochastic rounding keeps the expectation exact.
    // The reference divides the point count by ss^2 here (its
    // `reduce_point_count`), reasoning that an output pixel gathers ss^2
    // buffer samples so each needs proportionally fewer points.
    //
    // That holds when a pixel's colour comes from many overlapping gaussians
    // along a ray, as in a 3D scene. It does not hold for flat opaque
    // billboards: supersampling multiplies the buffer area by ss^2, so
    // dividing the points as well leaves the SAME points spread over four
    // times the pixels, and the gaps show up as speckle rather than as
    // slightly softer edges. Measured on a real sidecar, coverage stalled at
    // ~87% no matter how far point density was raised.
    //
    // Scaling by ss^2 instead of dividing keeps per-buffer-pixel density fixed
    // as supersampling rises, which is what an opaque image needs.
    if (uniforms.unbiased_sampling != 0u) {
        let samples_per_pixel = f32(uniforms.supersampling_factor * uniforms.supersampling_factor);
        if (samples_per_pixel > 1.0) {
            let u = pcg2d(&seed);
            count = stochastic_round(f32(count) / samples_per_pixel, u.x);
        }
    }
    if (count == 0u) {
        return;
    }
    count = min(count, uniforms.max_points_per_gaussian);

    // Claim a contiguous run of work-list slots with one atomic.
    //
    // This replaces a prefix-sum pass. The scan existed only to hand each
    // gaussian a distinct range, and it did so from a single workgroup walking
    // the whole list in sequence -- which measured as the entire frame cost.
    // An atomic bump gives the same guarantee in parallel: the ranges are
    // disjoint because the counter is atomic, and their ORDER does not matter
    // because the splat pass reads every entry independently.
    // A COUNT, not a list. The list this used to write was sized at the full
    // gaussian capacity and never read back by anything.
    atomicAdd(&counters[1], 1u);

    // Record the UNTHINNED demand, so the next frame knows how oversubscribed
    // this one was. Always counted, even for gaussians whose points are
    // dropped below, or the feedback would only ever see the part that fit and
    // could never report an overflow.
    atomicAdd(&counters[2], count);

    // Thin proportionally when the frame wants more points than the list holds.
    //
    // Without this, slots go to whoever claims first and the rest of the frame
    // gets nothing. Claim order follows the gaussian buffer, which is
    // allocation order -- so the images that happened to load earliest kept
    // full detail while later ones silently lost most of their points, and the
    // boundary moved whenever the camera changed what was visible. That is
    // what made billboards appear and disappear with distance and orientation:
    // not culling, but an unfair queue.
    //
    // The ratio comes from the PREVIOUS frame's demand, because a gaussian
    // cannot know this frame's total until every other gaussian has been
    // preprocessed. One frame of lag is acceptable: the demand moves smoothly
    // as the camera does, and the alternative is a second dispatch and a
    // barrier. `clear` carried that number into `counters[3]`.
    let thin = thin_permille(atomicLoad(&counters[3]), uniforms.max_points);
    if (thin < THIN_PERMILLE_MAX) {
        let u = pcg2d(&seed);
        count = stochastic_round(f32(count) * f32(thin) * 0.001, u.x);
        if (count == 0u) {
            return;
        }
    }

    let base = atomicAdd(&counters[0], count);
    let capacity = uniforms.max_points;
    if (base >= capacity) {
        // Still full: thinning uses the previous frame's ratio, so a sudden
        // change can overshoot for one frame. Dropping here is the backstop,
        // not the normal path.
        return;
    }
    let writable = min(count, capacity - base);
    for (var i = 0u; i < writable; i = i + 1u) {
        work_list[base + i] = index;
    }
}

// ---------------------------------------------------------------------------
// splat
// ---------------------------------------------------------------------------

/// Index into the image buffer.
///
/// Passes are the FASTEST-varying dimension: one pixel's passes are adjacent,
/// and consecutive pixels are `pass_count` entries apart. This matches the
/// reference's `posToMemory`, which also puts the pass index innermost.
///
/// The resolve loop's innermost iteration is over passes at a FIXED pixel, so
/// this is the layout it wants. The previous arrangement had it backwards --
/// passes outermost, one pass's pixels contiguous -- which reads correct until
/// you notice that nothing ever walks a single pass in pixel order. At
/// 1920x1200 with 16 passes that put the 16 reads for one output pixel
/// 17.6 MiB apart: 16 separate cache lines, 16 separate pages, for a gather
/// that now fits in two lines.
///
/// The splat pass gains as well, though less: neighbouring points from one
/// gaussian land in neighbouring pixels either way, but their per-pass strides
/// were previously a whole image apart.
fn buffer_index(x: u32, y: u32, pass_index: u32) -> u32 {
    let pixel = y * uniforms.buffer_size.x + x;
    return pixel * uniforms.pass_count + pass_index;
}

@compute @workgroup_size(WORKGROUP_SIZE)
fn splat(@builtin(global_invocation_id) gid: vec3<u32>) {
    let point_index = flat_index(gid);
    // The counter can exceed the work list when more points were claimed than
    // fit, so it is clamped rather than trusted.
    let total_points = min(atomicLoad(&counters[0]), uniforms.max_points);
    if (point_index >= total_points) {
        return;
    }

    let gaussian_index = work_list[point_index];
    let billboard_index = find_billboard(gaussian_index);
    let billboard = billboards[billboard_index];
    let projected = project_gaussian(billboard, gaussian_index - billboard.gaussian_offset);
    if (!projected.valid) {
        return;
    }

    let depth_bits = pack_view_depth(projected.view_z, uniforms.near_plane, uniforms.far_plane);
    let color_bits = pack_color(projected.color);

    // The sample position is built from the projected axes rather than from
    // the covariance's Cholesky factor. The two are equivalent in
    // distribution -- [u v] and L both map two standard normals onto the same
    // ellipse -- but the axes also carry the gaussian's own local frame, which
    // is what lets a sample be clipped against the source image below.

    var seed = make_seed(point_index, uniforms.frame);

    for (var pass_index = 0u; pass_index < uniforms.pass_count; pass_index = pass_index + 1u) {
        let u = pcg2d(&seed);
        // Corrected sampling draws from the gaussian *conditioned on the point
        // being splatted at all*, keeping the probability of splatting nothing
        // at exactly 1 - alpha even when points collide. Plain sampling always
        // places the point, which is what an opaque image wants.
        var offset: vec2<f32>;
        if (uniforms.unbiased_sampling != 0u) {
            offset = corrected_box_muller(u.x, u.y, projected.opacity);
        } else {
            offset = box_muller(u.x, u.y);
        }

        // The SAME pair of normals, expressed in both spaces.
        //
        // Screen space decides which pixel the sample hits. Image space
        // decides whether the sample is inside the picture at all: the two
        // normals scale the gaussian's own local axes, so `local` is an offset
        // in normalized image units and `image_position` is where on the
        // source image this sample came from. Deriving both from one draw
        // keeps them exactly consistent -- sampling twice would let a sample
        // pass the clip in one space and land somewhere else in the other.
        // The v component is NEGATED, because quad space has y up while image
        // space has y down: `project_gaussian` builds the local centre as
        // `(mean.x - 0.5, 0.5 - mean.y)`, so a positive step along the second
        // axis moves UP the quad and therefore towards SMALLER image y.
        // Without the flip this clip rejects the mirror image of the region it
        // should, trimming the wrong side of every rotated gaussian.
        let local = vec2<f32>(
            projected.image_scale.x * offset.x,
            -projected.image_scale.y * offset.y,
        );
        let cos_i = cos(projected.rotation);
        let sin_i = sin(projected.rotation);
        let image_position = projected.image_mean
            + vec2<f32>(
                local.x * cos_i - local.y * sin_i,
                local.x * sin_i + local.y * cos_i,
            );
        // Outside the source image: this sample belongs to no pixel of the
        // picture, so splatting it would paint colour beyond the billboard's
        // rectangle and fray its edge.
        if (image_position.x < 0.0 || image_position.x >= 1.0
            || image_position.y < 0.0 || image_position.y >= 1.0) {
            continue;
        }

        // Screen position of that same sample, through the projected axes.
        // Equivalent in distribution to the Cholesky form below, but written
        // from the axes so it stays consistent with the clip above.
        let sample = projected.pixel_mean
            + projected.screen_u * offset.x
            + projected.screen_v * offset.y;
        let pixel = vec2<i32>(floor(sample));

        if (pixel.x < projected.min_bounds.x || pixel.x >= projected.max_bounds.x
            || pixel.y < projected.min_bounds.y || pixel.y >= projected.max_bounds.y) {
            continue;
        }

        // Mahalanobis rejection, measured at the CENTRE of the pixel the
        // sample landed in. Using the floored corner instead biases every
        // delta by half a pixel away from the mean, which rejects samples that
        // should have landed -- worst for small gaussians, where half a pixel
        // is a large fraction of sigma.
        let delta = projected.pixel_mean - (vec2<f32>(pixel) + vec2<f32>(0.5));
        let sigma = -0.5 * (projected.conic.x * delta.x * delta.x
                          + projected.conic.z * delta.y * delta.y)
                    - projected.conic.y * delta.x * delta.y;
        if (sigma > 0.0) {
            continue;
        }
        let alpha = projected.opacity * exp(sigma);
        if (alpha < MIN_ALPHA) {
            continue;
        }

        let index = buffer_index(u32(pixel.x), u32(pixel.y), pass_index);
        // Depth in the high bits makes this single atomic the whole visibility
        // resolve: no sort, no blend order, no per-tile lists.
        //
        // Break exact depth ties randomly, or the atomicMin silently becomes a
        // DARKEST-WINS filter. Every gaussian of a camera-facing billboard lies
        // on one plane, so they pack bit-identical depths; the comparison then
        // falls through to the colour bits underneath, and the minimum of
        // `depth | R<<24 | G<<12 | B` is the darkest overlapping gaussian,
        // ordered by red. That biases a still frame dark and re-rolls the
        // winner whenever motion perturbs the depths, which is what made
        // brightness swing between moving and stationary.
        //
        // A random low tiebreak makes the winner uniform among the gaussians
        // that genuinely share a depth, independent of their colour.
        // The reference does a plain `if (imageBuffer[index] <= depth)
        // continue;` here, skipping the atomic when the pixel already holds
        // something nearer. It is NOT reproduced, because it measured as a
        // loss on this content -- twice, on a clean GPU:
        //
        //   single billboard, 16 passes : 12.7 ms -> 14.5 ms (median of 6)
        //   270-image viewer            : 82 fps  -> 73 fps, p99 29.5 -> 42.8
        //
        // The reference's scenes are 3D reconstructions with deep overdraw,
        // where most points land behind something and the load pays for
        // itself. A scatterplot of flat billboards is the opposite: each pixel
        // is covered by ONE image almost everywhere, so the extra load nearly
        // always says "go ahead" and buys nothing. It also serializes against
        // the atomic on the very pixels that are contended, which is what
        // moved p99 so much more than the mean.
        //
        // Per-image occlusion is the version of this idea that would pay here
        // -- one test per billboard instead of one per point -- and that is
        // what the frustum cull in lod.rs already does for the off-screen case.
        let tie = pcg2d(&seed);
        let jitter = u64(u32(tie.x * f32(DEPTH_TIEBREAK_MAX)));
        atomicMin(
            &image_buffer[index],
            depth_bits
                | (u64(billboard_tag(billboard_index)) << BILLBOARD_TAG_SHIFT)
                | (jitter << DEPTH_TIEBREAK_SHIFT)
                | color_bits,
        );
    }
}

// ---------------------------------------------------------------------------
// resolve
// ---------------------------------------------------------------------------

/// Average of whatever landed in the pixels around `(x, y)`.
///
/// `filled` is the answer to "is this an interior hole?", kept as its own
/// field rather than inferred from the depth. Device depth is a legitimate
/// 0.0 under reverse-Z -- that is the FAR plane -- so a `depth > 0` test
/// silently rejects every distant fill, which is exactly the bug that made
/// this function appear to do nothing at all.
///
/// The neighbourhood is read from the IMAGE BUFFER rather than from the
/// resolved texture, because the resolve pass writes that texture
/// concurrently: a neighbour's resolved value may or may not exist yet, which
/// would make the result depend on workgroup scheduling. The image buffer is
/// complete before this pass begins, so reading it is deterministic.
struct NeighbourFill {
    color: vec3<f32>,
    /// Per-channel standard deviation of the samples averaged, so the filled
    /// pixel can be accumulated with the same clamp a sampled one gets.
    spread: vec3<f32>,
    device_depth: f32,
    filled: bool,
}

/// Is `(x, y)` covered by at least one sample?
fn pixel_is_covered(x: i32, y: i32) -> bool {
    if (x < 0i || y < 0i
        || x >= i32(uniforms.output_size.x)
        || y >= i32(uniforms.output_size.y)) {
        return false;
    }
    let ss = uniforms.supersampling_factor;
    for (var dy = 0u; dy < ss; dy = dy + 1u) {
        for (var dx = 0u; dx < ss; dx = dx + 1u) {
            let bx = u32(x) * ss + dx;
            let by = u32(y) * ss + dy;
            if (bx >= uniforms.buffer_size.x || by >= uniforms.buffer_size.y) {
                continue;
            }
            for (var p = 0u; p < uniforms.pass_count; p = p + 1u) {
                if (atomicLoad(&image_buffer[buffer_index(bx, by, p)]) != empty_pixel()) {
                    return true;
                }
            }
        }
    }
    return false;
}

fn fill_from_neighbours(x: u32, y: u32) -> NeighbourFill {
    /// How far to search for cover, in output pixels.
    ///
    /// A hole is a run of consecutive misses, so its width scales with the
    /// PROJECTED gaussian size and therefore grows as the camera approaches.
    /// A fixed 3x3 kernel has a distance past which it simply stops working.
    /// Measured on a real sidecar, the furthest a hole pixel sits from cover:
    ///
    ///   zoom   holes   max distance to cover   largest cluster
    ///   0.5x       2                       1                 1
    ///     1x     215                       1                 9
    ///     2x    5875                       3                78
    ///     4x   49808                       5               282
    ///
    /// That is d ~= 1.3 * zoom, about 0.9 sigma of the projected gaussians.
    /// 8 covers well past the 4x case; a pixel still unresolved at that range
    /// stays transparent rather than borrowing colour from somewhere unrelated.
    let max_fill_radius = uniforms.fill_radius;

    var result: NeighbourFill;
    result.filled = false;
    if (max_fill_radius <= 0i) {
        // Fill disabled: every empty pixel stays transparent, which is the
        // behaviour to compare against.
        return result;
    }

    // Is this pixel ENCLOSED -- is there cover in all four directions?
    //
    // The test that matters is "am I inside the picture", and a ring-coverage
    // fraction answers a subtly different question. Inside a hole CLUSTER a
    // pixel's neighbours are themselves holes, so a mostly-uncovered ring
    // looks exactly like the billboard's edge; that gate rejected 55% of the
    // holes it was meant to fill, 89% of which were genuinely interior.
    //
    // Marching outwards in four directions separates them properly: a pinhole
    // has the photograph on every side, while a pixel past the edge has open
    // space on at least one. Measured against the billboard's true silhouette
    // at 4x zoom, this fills 95.1% of real interior holes while wrongly
    // filling 14% of edge pixels -- and an edge pixel filled from its
    // neighbours is a soft boundary, not a visible artifact.
    for (var axis = 0u; axis < 4u; axis = axis + 1u) {
        var step_x = 0i;
        var step_y = 0i;
        switch (axis) {
            case 0u: { step_x = 1i; }
            case 1u: { step_x = -1i; }
            case 2u: { step_y = 1i; }
            default: { step_y = -1i; }
        }
        var found = false;
        for (var r = 1i; r <= max_fill_radius; r = r + 1i) {
            if (pixel_is_covered(i32(x) + step_x * r, i32(y) + step_y * r)) {
                found = true;
                break;
            }
        }
        if (!found) {
            // Open space this way: the edge of the image, so leave it
            // transparent rather than painting past the billboard.
            return result;
        }
    }

    // Enclosed, so gather colour from the nearest ring that has any cover.
    // Nearly every hole resolves at radius 1, so this almost always reads the
    // same 8 pixels the original 3x3 kernel did.
    let ss = uniforms.supersampling_factor;
    for (var radius = 1i; radius <= max_fill_radius; radius = radius + 1i) {
        var total = vec3<f32>(0.0);
        var total_squared = vec3<f32>(0.0);
        var samples = 0u;
        var nearest = 1.0;

        for (var oy = -radius; oy <= radius; oy = oy + 1i) {
            for (var ox = -radius; ox <= radius; ox = ox + 1i) {
                // The ring only: inner pixels were read at a smaller radius,
                // and re-reading them would weight the centre and blur across
                // the hole rather than interpolate over it.
                if (abs(ox) != radius && abs(oy) != radius) {
                    continue;
                }
                let nx = i32(x) + ox;
                let ny = i32(y) + oy;
                if (nx < 0i || ny < 0i
                    || nx >= i32(uniforms.output_size.x)
                    || ny >= i32(uniforms.output_size.y)) {
                    continue;
                }
                for (var dy = 0u; dy < ss; dy = dy + 1u) {
                    for (var dx = 0u; dx < ss; dx = dx + 1u) {
                        let bx = u32(nx) * ss + dx;
                        let by = u32(ny) * ss + dy;
                        if (bx >= uniforms.buffer_size.x
                            || by >= uniforms.buffer_size.y) {
                            continue;
                        }
                        for (var pass_index = 0u;
                             pass_index < uniforms.pass_count;
                             pass_index = pass_index + 1u) {
                            let value = atomicLoad(
                                &image_buffer[buffer_index(bx, by, pass_index)],
                            );
                            if (value == empty_pixel()) {
                                continue;
                            }
                            let sample_color = unpack_color(value);
                            total = total + sample_color;
                            total_squared = total_squared + sample_color * sample_color;
                            samples = samples + 1u;
                            let depth_bits = u32(value >> DEPTH_SHIFT);
                            nearest = min(nearest, f32(depth_bits) / f32(DEPTH_MAX));
                        }
                    }
                }
            }
        }

        if (samples == 0u) {
            continue;
        }

        // Depth through the camera's own projection, exactly as the main path
        // does it, so a filled pixel depth-tests identically to a sampled one.
        let view_distance = uniforms.near_plane
            + nearest * (uniforms.far_plane - uniforms.near_plane);
        let clip = uniforms.projection * vec4<f32>(0.0, 0.0, -view_distance, 1.0);
        let mean = total / f32(samples);
        result.color = mean;
        result.spread = sqrt(max(
            total_squared / f32(samples) - mean * mean,
            vec3<f32>(0.0),
        ));
        result.device_depth = select(0.0, clip.z / clip.w, clip.w != 0.0);
        result.filled = true;
        return result;
    }

    return result;
}

/// Blends `current` with the reprojected previous frame.
///
/// Shared by both resolve paths -- a pixel the splat pass covered and a hole
/// filled from its neighbours -- so a filled pixel is denoised exactly like
/// its surroundings. Returning the raw fill instead left it as a SINGLE-frame
/// estimate inside a neighbourhood of ~10-frame averages, and that mismatch
/// reads as flicker on precisely the pixels the fill was meant to repair.
///
/// `spread` is the per-channel standard deviation of whatever samples produced
/// `current`; it sets how far history may stray before it is clamped back.
/// Where a pixel's surface point sat in the PREVIOUS frame.
///
/// This is the one derivation behind both temporal consumers: the history
/// blend, which needs it to fetch the sample that saw this same surface point,
/// and the motion vector texture an external upscaler reads. Computing it once
/// is what keeps them from disagreeing -- a motion vector that did not match
/// the reprojection the accumulator used would tell the upscaler to fetch a
/// different pixel than the one this shader blended, and the two corrections
/// would fight.
struct Reprojection {
    /// Previous-frame pixel coordinates, in output pixels.
    pixel: vec2<f32>,
    /// Previous-frame device depth, for rejecting a different surface.
    device_depth: f32,
    /// False when the point is behind the previous camera, or the unprojection
    /// was degenerate. Nothing downstream may use the other fields then.
    valid: bool,
}

/// `previous_clip_from_world` selects the space the answer comes back in.
///
/// The history blend passes the JITTERED previous view-projection, because the
/// history texture it samples was itself rendered with that frame's jitter, so
/// the sample it wants sits at the jittered position. The motion vector passes
/// the UNJITTERED one, because an external upscaler is told the jitter
/// separately and would otherwise apply it twice.
fn reproject(
    x: u32,
    y: u32,
    device_depth: f32,
    previous_clip_from_world: mat4x4<f32>,
) -> Reprojection {
    var result: Reprojection;
    result.pixel = vec2<f32>(0.0);
    result.device_depth = 0.0;
    result.valid = false;

    // This pixel's world position, from its own depth.
    let ndc = vec3<f32>(
        (f32(x) + 0.5) / f32(uniforms.output_size.x) * 2.0 - 1.0,
        1.0 - (f32(y) + 0.5) / f32(uniforms.output_size.y) * 2.0,
        device_depth,
    );
    //
    // Kept HOMOGENEOUS rather than divided through by `w`. Bevy's perspective
    // projection is infinite reverse-Z, so device depth 0 -- the background --
    // unprojects to `w == 0`: a direction, not a position, and dividing by it
    // is undefined. Carrying the homogeneous point through the previous
    // view-projection handles that case and every finite one identically.
    // It is also correctly oriented without a sign fix: this frame's
    // view-projection maps `world` back to `(ndc, 1)`, whose `w` is positive,
    // so `world.w` is never negative for a pixel this camera can see, and the
    // perspective divide below cancels the scale it carries.
    //
    // Bailing out at `w == 0` instead is what gave every background pixel zero
    // motion while the camera turned. See `store_background_motion`.
    let world = uniforms.inverse_view_projection * vec4<f32>(ndc, 1.0);
    if (world.w < 0.0) {
        return result;
    }
    let previous_clip = previous_clip_from_world * world;
    if (previous_clip.w <= 0.0) {
        return result;
    }
    let previous_ndc = previous_clip.xyz / previous_clip.w;
    result.pixel = vec2<f32>(
        (previous_ndc.x * 0.5 + 0.5) * f32(uniforms.output_size.x),
        (0.5 - previous_ndc.y * 0.5) * f32(uniforms.output_size.y),
    );
    result.device_depth = previous_ndc.z;
    result.valid = true;
    return result;
}

/// Writes this pixel's screen-space motion for an external upscaler.
///
/// The convention is the one DLSS and FSR expect: a delta in pixels pointing
/// BACKWARDS in time, from where the surface point is now to where it was.
/// A pixel whose point was behind the previous camera has no meaningful
/// history, and writes zero. That is a genuine absence of information, unlike
/// an EMPTY pixel, which still has a well-defined motion -- see
/// `store_background_motion`.
fn store_motion(x: u32, y: u32, device_depth: f32) {
    let coords = vec2<i32>(i32(x), i32(y));
    let reprojected = reproject(
        x,
        y,
        device_depth,
        uniforms.previous_unjittered_view_projection,
    );
    if (!reprojected.valid) {
        textureStore(motion_output, coords, vec4<f32>(0.0, 0.0, 0.0, 0.0));
        return;
    }
    // BOTH ends of the delta must be unjittered, not just the previous one.
    // This pixel's centre sits where it does BECAUSE of this frame's jitter,
    // so the unjittered position it stands for is its centre less that
    // offset. Subtracting it from only one end would leave a residual equal
    // to the jitter itself, which is a sub-pixel wobble at exactly the
    // frequency the upscaler is trying to resolve.
    let current_pixel = vec2<f32>(f32(x) + 0.5, f32(y) + 0.5) - uniforms.jitter_pixels;
    let motion = reprojected.pixel - current_pixel;
    textureStore(motion_output, coords, vec4<f32>(motion, 0.0, 0.0));
}

/// Device depth of the background: infinitely far, under Bevy's infinite
/// reverse-Z projection, where the near plane is 1.0 and depth falls towards 0
/// with distance.
const BACKGROUND_DEVICE_DEPTH: f32 = 0.0;

/// Writes the motion of a pixel that no surface covers.
///
/// An empty pixel still has to move with the camera. It shows the background,
/// and the background is infinitely far away, so its motion is exactly the
/// camera's ROTATION: translation cannot shift a point at infinity. Writing
/// zero here instead -- the previous behaviour -- tells the upscaler the
/// background is fixed to the screen while the camera turns. NVIDIA's
/// troubleshooting list names this directly ("common places to miss out motion
/// vectors include ... the sky"): with zero motion behind a moving object, DLSS
/// fetches the history of the pixel it just left, and keeps drawing the object
/// where it USED to be. Small cubes are nearly all edge, so on them that reads
/// as lag; on billboards it smears their edges in motion.
fn store_background_motion(x: u32, y: u32) {
    store_motion(x, y, BACKGROUND_DEVICE_DEPTH);
}

fn accumulate_history(
    x: u32,
    y: u32,
    current: vec3<f32>,
    spread: vec3<f32>,
    device_depth: f32,
) -> vec3<f32> {
    var final_color = current;
    if (uniforms.history_blend > 0.0) {
        let reprojected = reproject(
            x,
            y,
            device_depth,
            uniforms.previous_view_projection,
        );
        if (reprojected.valid) {
            {
                let previous_pixel = reprojected.pixel;
                // Bilinear history fetch, done by hand.
                //
                // A nearest-neighbour `textureLoad(floor(p))` is what produced
                // the moving grid. Reprojection offsets vary SMOOTHLY across
                // the screen, so flooring them quantizes a smooth field into
                // bands: every pixel in a band snaps to the same history texel
                // and inherits its noise, while the next band over snaps to a
                // different one. The band edges are the grid, and they sweep
                // across the image as the camera approaches or recedes because
                // that is what moves the offsets through their rounding
                // boundaries.
                //
                // Interpolating instead makes the history a continuous
                // function of the reprojected position, so there is no
                // boundary left to see. The texture is bound unfilterable --
                // depth has to be compared exactly -- so the four taps are
                // combined explicitly rather than by a sampler.
                let base = floor(previous_pixel - vec2<f32>(0.5));
                let frac = previous_pixel - vec2<f32>(0.5) - base;
                let limit = vec2<i32>(uniforms.output_size) - vec2<i32>(1);
                let c00 = clamp(vec2<i32>(base), vec2<i32>(0), limit);
                let c11 = clamp(vec2<i32>(base) + vec2<i32>(1), vec2<i32>(0), limit);
                let c10 = vec2<i32>(c11.x, c00.y);
                let c01 = vec2<i32>(c00.x, c11.y);

                let inside = previous_pixel.x >= 0.0
                    && previous_pixel.y >= 0.0
                    && previous_pixel.x < f32(uniforms.output_size.x)
                    && previous_pixel.y < f32(uniforms.output_size.y);
                if (inside) {
                    let h00 = textureLoad(color_history, c00, 0);
                    let h10 = textureLoad(color_history, c10, 0);
                    let h01 = textureLoad(color_history, c01, 0);
                    let h11 = textureLoad(color_history, c11, 0);
                    let history = mix(
                        mix(h00, h10, frac.x),
                        mix(h01, h11, frac.x),
                        frac.y,
                    );

                    // Depth is tested at the NEAREST texel, not interpolated.
                    // Averaging depth across a silhouette invents a value that
                    // lies on neither surface, which would let history leak
                    // across exactly the edges this test exists to protect.
                    let nearest = clamp(
                        vec2<i32>(floor(previous_pixel)),
                        vec2<i32>(0),
                        limit,
                    );
                    // Reject history from a different surface. Without this a
                    // newly disoccluded pixel blends in the colour of whatever
                    // used to be in front of it, which trails behind moving
                    // billboards as a ghost.
                    let history_depth = textureLoad(depth_history, nearest, 0).r;
                    let expected_depth = reprojected.device_depth;
                    let matches = history.a > 0.0
                        && abs(history_depth - expected_depth)
                            <= HISTORY_DEPTH_TOLERANCE * max(abs(expected_depth), 1.0e-6);
                    if (matches) {
                        // Clamp the history into the range THIS frame's own
                        // samples actually span, then blend.
                        //
                        // The depth test rejects history from a different
                        // SURFACE, but not history that is merely stale: a
                        // pixel whose colour is changing keeps mixing in a
                        // value from up to 22 frames back at blend 0.9, and
                        // that trail is the smearing. Clamping bounds how far
                        // the history may disagree with present evidence, so a
                        // pixel that changed snaps to the new colour in one
                        // frame while a pixel that did not still averages its
                        // noise away across many.
                        //
                        // The bound is the sample mean plus or minus a
                        // multiple of the sample standard deviation, which is
                        // the quantity the resolve loop already has. Using the
                        // spread rather than a fixed tolerance makes it
                        // self-scaling: a flat region has a tight spread and
                        // holds its history hard, while an edge -- where the
                        // samples genuinely disagree -- allows more.
                        let mean = current;
                        // Floored, so quantisation cannot close the window
                        // entirely -- see HISTORY_CLAMP_FLOOR.
                        let deviation = max(spread, vec3<f32>(HISTORY_CLAMP_FLOOR));
                        let lo = mean - HISTORY_CLAMP_DEVIATIONS * deviation;
                        let hi = mean + HISTORY_CLAMP_DEVIATIONS * deviation;
                        let clamped = clamp(history.rgb, lo, hi);
                        final_color = mix(current, clamped, uniforms.history_blend);
                    }
                }
            }
        }
    }

    return final_color;
}

@compute @workgroup_size(8, 8)
fn resolve(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = gid.x;
    let y = gid.y;
    if (x >= uniforms.output_size.x || y >= uniforms.output_size.y) {
        return;
    }

    let ss = uniforms.supersampling_factor;

    // FIRST: which billboard is nearest here?
    //
    // Two passes over the same samples, because the colour average must
    // include only the samples belonging to the FRONTMOST image, and which
    // image that is cannot be known until every sample has been seen.
    // Averaging them all blends a near billboard with whatever is behind it
    // wherever the near one fails to win every pass, which is the
    // "transparency" that no amount of hole filling could fix.
    //
    // The frontmost sample's TAG is what the second loop matches on, not its
    // depth. A depth threshold cannot work here: a tilted billboard spans more
    // depth than the gap to its neighbour, so every threshold either merges
    // two images or splits one -- and splitting one discards its own samples,
    // which is what fizzled at middle distance.
    var nearest_depth = 1.0;
    var nearest_tag = 0u;
    var any = false;
    for (var dy = 0u; dy < ss; dy = dy + 1u) {
        for (var dx = 0u; dx < ss; dx = dx + 1u) {
            let bx = x * ss + dx;
            let by = y * ss + dy;
            if (bx >= uniforms.buffer_size.x || by >= uniforms.buffer_size.y) {
                continue;
            }
            for (var p = 0u; p < uniforms.pass_count; p = p + 1u) {
                let value = atomicLoad(&image_buffer[buffer_index(bx, by, p)]);
                if (value == empty_pixel()) {
                    continue;
                }
                let depth_bits = u32(value >> DEPTH_SHIFT);
                // Smaller packed depth is nearer, the same ordering the
                // atomicMin relied on.
                let depth = f32(depth_bits) / f32(DEPTH_MAX);
                if (!any || depth < nearest_depth) {
                    nearest_depth = depth;
                    nearest_tag = unpack_billboard_tag(value);
                }
                any = true;
            }
        }
    }

    // SECOND: average only the samples on that surface.
    var color = vec3<f32>(0.0);
    // Sum of squares, for the per-pixel spread the history clamp needs. The
    // samples are already being visited, so this costs one fma per sample and
    // saves a separate neighbourhood pass.
    var color_squared = vec3<f32>(0.0);
    var hits = 0u;
    if (any) {
        for (var dy = 0u; dy < ss; dy = dy + 1u) {
            for (var dx = 0u; dx < ss; dx = dx + 1u) {
                let bx = x * ss + dx;
                let by = y * ss + dy;
                if (bx >= uniforms.buffer_size.x || by >= uniforms.buffer_size.y) {
                    continue;
                }
                for (var p = 0u; p < uniforms.pass_count; p = p + 1u) {
                    let value = atomicLoad(&image_buffer[buffer_index(bx, by, p)]);
                    if (value == empty_pixel()) {
                        continue;
                    }
                    // A different image that happened to win this pass.
                    // Averaging it in is what made billboards look
                    // see-through; matching on the TAG keeps every sample of
                    // the frontmost billboard, however much depth it spans.
                    if (unpack_billboard_tag(value) != nearest_tag) {
                        continue;
                    }
                    hits = hits + 1u;

                    // Through the shared unpack, so the layout is stated once.
                    let sample_color = unpack_color(value);
                    color = color + sample_color;
                    color_squared = color_squared + sample_color * sample_color;
                }
            }
        }
    }

    let coords = vec2<i32>(i32(x), i32(y));
    if (hits == 0u) {
        // No sample landed here. That has two very different causes, and
        // telling them apart is what this block does.
        //
        // A pixel BEYOND the billboard is genuinely empty and must stay
        // transparent, or images would grow a halo.
        //
        // A pixel INSIDE one is a sampling artifact -- a pinhole in an opaque
        // photograph. Measured on a real sidecar, 76-93% of empty pixels are
        // of this second kind, and leaving them transparent is what lets
        // whatever sits behind the billboard show through the picture. That is
        // the reported symptom: a fully-occluding billboard looks fine because
        // the background is black, while a partial occlusion shows the image
        // behind it through the holes.
        //
        // Stochastic splatting cannot close these by construction: a pixel is
        // covered only if some point lands in it, and the probability of a
        // miss is never zero. More passes shrink it (8 passes 98.8%, 16
        // passes 99.5% at 4x zoom) but no setting reaches 100%.
        //
        // So an interior pinhole is filled from its neighbours instead. This
        // is an interpolation over a region the neighbours already describe,
        // not invented detail: the gaussians overlapping this pixel are the
        // same ones that coloured the pixels beside it.
        let filled = fill_from_neighbours(x, y);
        if (filled.filled) {
            // Accumulated like any other pixel. Returning the raw fill here
            // instead left it as a SINGLE-frame estimate sitting inside a
            // neighbourhood of ~10-frame averages (history_blend 0.9), so
            // every filled pixel flickered against smooth surroundings --
            // which reads as residual speckle even though the hole is gone.
            //
            // The spread passed in is the one measured over the neighbours the
            // fill averaged, so the clamp still bounds how far history may
            // stray from present evidence.
            let accumulated = accumulate_history(
                x,
                y,
                filled.color,
                filled.spread,
                filled.device_depth,
            );
            textureStore(color_output, coords, vec4<f32>(accumulated, 1.0));
            textureStore(
                depth_output,
                coords,
                vec4<f32>(filled.device_depth, 0.0, 0.0, 0.0),
            );
            store_motion(x, y, filled.device_depth);
            return;
        }

        // Genuinely outside the image: transparent, at the far plane, so the
        // composite fragment loses the depth test against any real geometry.
        let far_clip = uniforms.projection * vec4<f32>(0.0, 0.0, -uniforms.far_plane, 1.0);
        textureStore(color_output, coords, vec4<f32>(0.0, 0.0, 0.0, 0.0));
        textureStore(
            depth_output,
            coords,
            vec4<f32>(select(0.0, far_clip.z / far_clip.w, far_clip.w != 0.0), 0.0, 0.0, 0.0),
        );
        // No surface here, but the background behind it still moves with the
        // camera -- see `store_background_motion`.
        store_background_motion(x, y);
        return;
    }

    // Linear view distance of the nearest sample, back out of the normalized
    // depth field.
    let view_distance = uniforms.near_plane
        + nearest_depth * (uniforms.far_plane - uniforms.near_plane);
    // Through the real projection: a point that far down the view axis, in
    // whatever depth convention this camera uses.
    let clip = uniforms.projection * vec4<f32>(0.0, 0.0, -view_distance, 1.0);
    let device_depth = select(0.0, clip.z / clip.w, clip.w != 0.0);

    // Colour is the mean over the sample slots that were actually hit. Slots
    // nothing landed in carry no information and must not be averaged in, or
    // an undersampled pixel would darken towards black.
    let resolved = color / f32(hits);

    // Alpha answers "is anything here?", NOT "how many samples landed?".
    //
    // Dividing hits by slots looks like coverage, but for an opaque image a
    // missed sample means UNDERSAMPLED, not transparent. At 16 passes a pixel
    // had to be hit by every single one to reach alpha 1.0, and measured on a
    // real sidecar only 44.8% of pixels managed it -- the other 55% rendered
    // semi-transparent and blended with the background and with each other.
    //
    // A pixel any sample reached is a pixel the image covers, so it is opaque.
    // Genuine gaps are the `hits == 0` case handled above, which writes alpha
    // 0 and the far plane.
    let coverage = 1.0;

    // Temporal accumulation: average this frame's noisy estimate with the
    // reprojected history.
    //
    // The splat pass is a stochastic sampler -- each frame draws an
    // INDEPENDENT point set, so a pixel's colour is a random variable whose
    // spread shows up as per-frame jitter. Raising the sample count reduces it
    // as 1/sqrt(n) and costs linearly; averaging across frames reduces it the
    // same way for almost nothing, because the previous result already exists.
    //
    // Reprojection is what makes this valid under motion: the pixel's world
    // position is recovered from its own depth and pushed through the previous
    // frame's view-projection, so the history sample compared against is the
    // one that saw the SAME surface point, not merely the same screen pixel.
    // Without that, a moving camera smears colour across the frame.
    let final_color = accumulate_history(
        x,
        y,
        resolved,
        sqrt(max(color_squared / f32(hits) - resolved * resolved, vec3<f32>(0.0))),
        device_depth,
    );

    textureStore(color_output, coords, vec4<f32>(final_color, coverage));
    textureStore(depth_output, coords, vec4<f32>(device_depth, 0.0, 0.0, 0.0));
    store_motion(x, y, device_depth);
}
