//! GPU resources and dispatch for the splatting passes.
//!
//! Owns the compute pipelines, the persistent buffers, and the per-frame
//! encode. Everything here is expressed against `wgpu` types reached through
//! Bevy's `RenderDevice`/`RenderQueue`, so the passes can be tested headlessly
//! without standing up an App.

use bevy::prelude::*;
use bevy::render::render_resource::{
    BindGroupLayout, BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingType, Buffer,
    BufferBindingType, BufferDescriptor, BufferUsages, CachedComputePipelineId,
    ComputePipelineDescriptor, PipelineCache, ShaderStages, StorageTextureAccess, TextureFormat,
    TextureViewDimension,
};
use bevy::render::renderer::{RenderDevice, RenderQueue};

use super::SplatSettings;

/// Threads per workgroup for the 1D passes. Must match `WORKGROUP_SIZE` in
/// `splat.wgsl`, which uses it to flatten the 2D dispatch grid back into a
/// linear index -- a mismatch makes every invocation read the wrong element.
pub const WORKGROUP_SIZE: u32 = 256;

/// Alignment that `Queue::write_buffer` requires of its offset — wgpu's
/// `COPY_BUFFER_ALIGNMENT`.
///
/// Spelled out rather than imported because wgpu is reached only through Bevy
/// here. An 18-byte record means only even gaussian slots produce a legal
/// offset, which is why `SpanAllocator` allocates in pairs.
const COPY_BUFFER_ALIGNMENT: u64 = 4;

/// `u32` slots in the counters buffer. See its creation for the layout.
pub const COUNTER_SLOTS: usize = 4;

/// Bytes per gaussian on the GPU, matching the on-disk record.
pub const BYTES_PER_GAUSSIAN: u32 = spatial_splat::BYTES_PER_GAUSSIAN as u32;

/// Uniform block handed to every pass.
///
/// `repr(C)` with explicit padding to satisfy WGSL's std140-like uniform
/// layout: `mat4x4` needs 16-byte alignment and the struct is rounded up to a
/// multiple of 16. Getting this wrong shifts every field after the offending
/// one, which reads as a plausible-but-wrong camera rather than as an error.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SplatUniforms {
    pub view: [[f32; 4]; 4],
    pub view_projection: [[f32; 4]; 4],
    pub projection: [[f32; 4]; 4],
    pub buffer_size: [u32; 2],
    pub output_size: [u32; 2],
    pub near_plane: f32,
    pub far_plane: f32,
    pub frame: u32,
    pub billboard_count: u32,
    pub supersampling_factor: u32,
    pub pass_count: u32,
    pub max_points_per_gaussian: u32,
    pub max_points: u32,
    /// Width, in workgroups, of the 2D dispatch grid. Must match what was
    /// actually dispatched or every invocation reads the wrong element.
    pub dispatch_grid_width: u32,
    /// Non-zero selects the paper's opacity-corrected sampler.
    pub unbiased_sampling: u32,
    pub point_density: f32,
    /// Highest gaussian slot any resident instance reaches, bounding the
    /// preprocess dispatch's rounded-up tail.
    ///
    /// Takes the slot that was explicit padding, so the block is still a
    /// multiple of 16 bytes and the matrices after it stay aligned.
    pub gaussian_extent: u32,
    /// Previous frame's view-projection, for reprojecting the history buffer.
    pub previous_view_projection: [[f32; 4]; 4],
    /// Inverse of this frame's view-projection, to recover world position.
    pub inverse_view_projection: [[f32; 4]; 4],
    /// Weight on the reprojected history; 0 disables accumulation.
    pub history_blend: f32,
    /// Interior-hole fill search radius in output pixels; 0 disables it.
    pub fill_radius: i32,
    /// This frame's sub-pixel camera jitter, in output pixels.
    ///
    /// Reported to the shader so it can be subtracted where an unjittered
    /// position is wanted, and handed to an external upscaler, which needs to
    /// know the offset to resolve the samples it is accumulating. Takes the
    /// slots that were tail padding, so the block size is unchanged.
    pub jitter_pixels: [f32; 2],
    /// This frame's view-projection WITHOUT the jitter.
    ///
    /// Motion vectors are expressed in unjittered screen space, because the
    /// jitter is communicated to the upscaler separately; folding it into the
    /// motion as well would apply it twice. The jittered matrix stays in
    /// `view_projection`, since that is what actually places the splats.
    pub unjittered_view_projection: [[f32; 4]; 4],
    /// Previous frame's unjittered view-projection, the other half of the
    /// motion vector derivation.
    pub previous_unjittered_view_projection: [[f32; 4]; 4],
}

/// One resident image's placement, matching `BillboardInstance` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct BillboardInstance {
    pub transform: [[f32; 4]; 4],
    pub gaussian_offset: u32,
    pub gaussian_count: u32,
    pub extent: [f32; 2],
}

/// Persistent GPU buffers. Sized once from the settings and reused every
/// frame: reallocating per frame would stall on the very frames that are
/// already the most expensive.
pub struct SplatBuffers {
    pub uniforms: Buffer,
    /// All resident gaussians, as raw words. The allocator in `residency.rs`
    /// hands out spans of this.
    pub gaussians: Buffer,
    pub billboards: Buffer,
    pub work_list: Buffer,
    pub counters: Buffer,
    pub image: Buffer,
    /// Gaussian slots the buffer can hold.
    pub gaussian_capacity: u32,
    /// Billboard instance slots the instance buffer can hold.
    pub billboard_capacity: u32,
    pub max_points: u32,
    /// Supersampled pixel * pass slots the image buffer was sized for.
    ///
    /// Recorded so both a window resize and a runtime pass-count change can be
    /// detected rather than assumed not to happen. The image buffer is the one
    /// GPU resource here whose size depends on the viewport and quality mode,
    /// and nothing else in the frame path fails when it is too small: `splat`
    /// writes and `resolve` reads are index arithmetic, which wgpu compiles
    /// under `Restrict` when the device lacks `robustBufferAccess2` and leaves
    /// `Unchecked` when it has it. Either way the API reports nothing -- the
    /// pixels past the end silently fold onto the last valid element or read
    /// another buffer's memory.
    pub image_slots: u64,
    /// Actual sample pass count the image buffer was sized for (may be lower
    /// than `SplatSettings::pass_count` if the requested pass count exceeded
    /// `max_storage_buffer_binding_size` or `max_buffer_size` at this viewport).
    pub image_pass_count: u32,
}

/// Largest gaussian count whose buffer still fits a single storage binding.
///
/// The budget is rounded DOWN to a whole word before dividing, because the
/// buffer size is later rounded UP to one. That ordering is the whole point:
/// this device reports 2^31 - 1, an odd number, where 119304647 gaussians is
/// 2147483646 bytes and fits -- but word-aligning that yields 2147483648, one
/// byte over, and `create_bind_group` rejects it outright. The failure is a
/// startup crash on exactly the machines whose budget reaches the limit, and
/// it does not reproduce on a device reporting a word-aligned limit.
fn gaussian_capacity_for_binding_limit(requested: u32, max_binding: u64) -> u32 {
    let aligned_budget = max_binding - max_binding % 4;
    let max_gaussians =
        (aligned_budget / u64::from(BYTES_PER_GAUSSIAN)).min(u64::from(u32::MAX)) as u32;
    requested.min(max_gaussians)
}

/// Negotiates `(gaussian_capacity, billboard_capacity, max_points)` against the
/// render device's storage binding and buffer size ceilings so CPU residency
/// (`SplatResidency`) and GPU storage buffers always agree on exact limits.
pub fn negotiate_capacities(
    settings: &SplatSettings,
    max_storage_binding: u64,
    max_buffer_size: u64,
) -> (u32, u32, u32) {
    let limit = max_storage_binding.min(max_buffer_size);
    let gaussian_capacity =
        gaussian_capacity_for_binding_limit(settings.gaussian_capacity, limit).max(2);
    let max_billboards =
        (limit / std::mem::size_of::<BillboardInstance>() as u64).min(u64::from(u32::MAX)) as u32;
    let billboard_capacity = settings.billboard_capacity.min(max_billboards).max(1);
    let max_points = settings
        .max_points
        .min((limit / 4).min(u64::from(u32::MAX)) as u32)
        .max(1);
    (gaussian_capacity, billboard_capacity, max_points)
}

/// Outcome of resizing the per-pixel splat image buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageResizeOutcome {
    /// Existing allocation already matches the required pixel * pass slots.
    Unchanged,
    /// A new buffer was allocated and the compute bind group must be rebuilt.
    Resized,
    /// Even a single sample pass at this viewport exceeds the device's storage
    /// buffer or binding size limit; no oversized buffer was allocated.
    ExceedsDeviceLimit,
}

/// Largest sample pass count (`1..=requested_passes`) whose 8-byte-per-slot
/// image buffer fits within both `max_storage_binding` and `max_buffer_size`,
/// or `None` when even a single pass at `buffer_pixels` exceeds the device
/// limit.
pub fn clamped_pass_count(
    requested_passes: u32,
    buffer_pixels: u64,
    max_storage_binding: u64,
    max_buffer_size: u64,
) -> Option<u32> {
    let requested = requested_passes.max(1);
    if buffer_pixels == 0 {
        return Some(requested);
    }
    let limit = max_storage_binding.min(max_buffer_size);
    let max_slots = limit / 8;
    let max_passes = (max_slots / buffer_pixels).min(u64::from(u32::MAX)) as u32;
    if max_passes == 0 {
        return None;
    }
    Some(requested.min(max_passes))
}

impl SplatBuffers {
    pub fn new(
        device: &RenderDevice,
        settings: &SplatSettings,
        buffer_pixels: u32,
    ) -> Option<Self> {
        let limits = device.limits();
        let max_binding = u64::from(limits.max_storage_buffer_binding_size);
        let max_buffer = limits.max_buffer_size;
        let (gaussian_capacity, billboard_capacity, max_points) =
            negotiate_capacities(settings, max_binding, max_buffer);
        if gaussian_capacity < settings.gaussian_capacity {
            let requested = settings.gaussian_buffer_bytes() / (1024 * 1024);
            let granted =
                u64::from(gaussian_capacity) * u64::from(BYTES_PER_GAUSSIAN) / (1024 * 1024);
            eprintln!(
                "Splat gaussian budget reduced from {requested} MiB to {granted} MiB: \
                 a single storage buffer binding cannot exceed \
                 {} MiB on this device",
                max_binding.min(max_buffer) / (1024 * 1024)
            );
        }

        let image_pass_count = clamped_pass_count(
            settings.pass_count,
            u64::from(buffer_pixels),
            max_binding,
            max_buffer,
        )?;
        let gaussian_bytes = u64::from(gaussian_capacity) * u64::from(BYTES_PER_GAUSSIAN);
        // The shader reads this as `array<u32>`, so the length must be a whole
        // number of words even when the gaussian count makes it odd.
        let gaussian_bytes = gaussian_bytes.next_multiple_of(4);
        let image_slots = u64::from(buffer_pixels.max(1)) * u64::from(image_pass_count);

        Some(Self {
            uniforms: device.create_buffer(&BufferDescriptor {
                label: Some("splat uniforms"),
                size: std::mem::size_of::<SplatUniforms>() as u64,
                usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            gaussians: device.create_buffer(&BufferDescriptor {
                label: Some("splat gaussians"),
                size: gaussian_bytes,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            billboards: device.create_buffer(&BufferDescriptor {
                label: Some("splat billboards"),
                size: u64::from(billboard_capacity)
                    * std::mem::size_of::<BillboardInstance>() as u64,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            work_list: device.create_buffer(&BufferDescriptor {
                label: Some("splat work list"),
                size: u64::from(max_points) * 4,
                usage: BufferUsages::STORAGE,
                mapped_at_creation: false,
            }),
            counters: device.create_buffer(&BufferDescriptor {
                label: Some("splat counters"),
                // Four u32 slots: [0] points claimed, [1] visible gaussians,
                // [2] this frame's unthinned demand, [3] last frame's, carried
                // across by `clear`. Slot 3 is what closes the thinning
                // feedback loop entirely on the GPU -- see `thin_permille` in
                // splat.wgsl. Sized exactly, so adding a counter means growing
                // this; `the_counter_buffer_holds_every_slot_the_shader_uses`
                // fails if the two drift apart.
                size: COUNTER_SLOTS as u64 * 4,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            image: device.create_buffer(&BufferDescriptor {
                label: Some("splat image buffer"),
                size: image_slots * 8,
                usage: BufferUsages::STORAGE,
                mapped_at_creation: false,
            }),
            gaussian_capacity,
            billboard_capacity,
            max_points,
            image_slots,
            image_pass_count,
        })
    }

    /// Rebuilds only the image buffer, for a new supersampled pixel count or
    /// sample pass count. Clamps the effective pass count to the device's
    /// buffer and storage binding limits and returns
    /// [`ImageResizeOutcome::ExceedsDeviceLimit`] without allocating if even
    /// one pass does not fit.
    pub fn resize_image(
        &mut self,
        device: &RenderDevice,
        settings: &SplatSettings,
        buffer_pixels: u32,
    ) -> ImageResizeOutcome {
        let limits = device.limits();
        let Some(effective_passes) = clamped_pass_count(
            settings.pass_count,
            u64::from(buffer_pixels),
            u64::from(limits.max_storage_buffer_binding_size),
            limits.max_buffer_size,
        ) else {
            return ImageResizeOutcome::ExceedsDeviceLimit;
        };
        self.image_pass_count = effective_passes;
        let slots = u64::from(buffer_pixels.max(1)) * u64::from(effective_passes);
        if self.image_slots == slots {
            return ImageResizeOutcome::Unchanged;
        }
        self.image = device.create_buffer(&BufferDescriptor {
            label: Some("splat image buffer"),
            size: slots * 8,
            usage: BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        self.image_slots = slots;
        ImageResizeOutcome::Resized
    }

    /// Total VRAM these buffers hold, for the budget report.
    #[allow(dead_code, reason = "reported by the debug panel work still to land")]
    pub fn total_bytes(&self) -> u64 {
        self.gaussians.size() + self.billboards.size() + self.work_list.size() + self.image.size()
    }

    /// Uploads one image's gaussians into its reserved span.
    ///
    /// `span_start` is a gaussian slot, converted to bytes here — the single
    /// place that conversion happens, so a slot/byte mix-up cannot silently
    /// overwrite a neighbouring image.
    pub fn write_gaussians(&self, queue: &RenderQueue, span_start: u32, records: &[u8]) {
        debug_assert_eq!(
            records.len() % spatial_splat::BYTES_PER_GAUSSIAN,
            0,
            "gaussian upload must be a whole number of records"
        );
        let offset = u64::from(span_start) * u64::from(BYTES_PER_GAUSSIAN);
        debug_assert!(
            offset + records.len() as u64 <= self.gaussians.size(),
            "gaussian upload runs past the buffer"
        );
        debug_assert_eq!(
            offset % COPY_BUFFER_ALIGNMENT,
            0,
            "write_buffer rejects a misaligned offset; spans come from \
             SpanAllocator precisely so this cannot happen"
        );
        // wgpu requires a 4-byte-aligned write size. An 18-byte record makes
        // an odd-length upload possible, so it is padded rather than refused.
        if records.len().is_multiple_of(4) {
            queue.write_buffer(&self.gaussians, offset, records);
        } else {
            let mut padded = records.to_vec();
            padded.resize(records.len().next_multiple_of(4), 0);
            queue.write_buffer(&self.gaussians, offset, &padded);
        }
    }
}

/// Compute pipelines for the five passes, plus the layouts they share.
#[derive(Resource)]
pub struct SplatPipelines {
    pub data_layout: BindGroupLayout,
    pub output_layout: BindGroupLayout,
    pub clear: CachedComputePipelineId,
    pub preprocess: CachedComputePipelineId,
    pub splat: CachedComputePipelineId,
    pub resolve: CachedComputePipelineId,
}

impl SplatPipelines {
    pub fn new(device: &RenderDevice, cache: &PipelineCache, shader: Handle<Shader>) -> Self {
        // Bevy 0.18 makes a pipeline descriptor carry bind group layout
        // DESCRIPTORS rather than created layouts, while `create_bind_group`
        // still needs the created `BindGroupLayout`. The entry lists are named
        // once here so the two can never drift apart -- a mismatch between
        // them is a validation error at dispatch time, not a compile error.
        let data_entries = [
            uniform_entry(0),
            storage_entry(1, true),
            storage_entry(2, true),
            storage_entry(3, false),
            storage_entry(4, false),
            storage_entry(5, false),
        ];
        let data_layout = device.create_bind_group_layout(Some("splat data layout"), &data_entries);
        let output_entries = [
            storage_texture_entry(0, TextureFormat::Rgba8Unorm),
            storage_texture_entry(1, TextureFormat::R32Float),
            // The history pair is sampled, not written. A texture cannot be
            // bound as a storage texture and read in the same pass, which
            // is why these are separate bindings over separate textures the
            // host swaps each frame.
            sampled_texture_entry(2),
            sampled_texture_entry(3),
            // Motion vectors, written alongside colour and depth.
            storage_texture_entry(4, TextureFormat::Rg32Float),
        ];
        let output_layout =
            device.create_bind_group_layout(Some("splat output layout"), &output_entries);

        let make = |label: &'static str, entry: &'static str| {
            cache.queue_compute_pipeline(ComputePipelineDescriptor {
                label: Some(label.into()),
                layout: vec![
                    BindGroupLayoutDescriptor::new("splat data layout", &data_entries),
                    BindGroupLayoutDescriptor::new("splat output layout", &output_entries),
                ],
                push_constant_ranges: Vec::new(),
                shader: shader.clone(),
                shader_defs: Vec::new(),
                entry_point: Some(entry.into()),
                zero_initialize_workgroup_memory: false,
            })
        };

        Self {
            clear: make("splat clear", "clear"),
            preprocess: make("splat preprocess", "preprocess"),
            splat: make("splat splat", "splat"),
            resolve: make("splat resolve", "resolve"),
            data_layout,
            output_layout,
        }
    }
}

fn uniform_entry(binding: u32) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::COMPUTE,
        ty: BindingType::Buffer {
            ty: BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// A read-only sampled texture binding, for the history buffers.
fn sampled_texture_entry(binding: u32) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::COMPUTE,
        ty: BindingType::Texture {
            // Unfilterable: the reprojection reads an exact texel with
            // `textureLoad`, so no sampler is involved and R32Float (which is
            // never filterable) stays legal.
            sample_type: bevy::render::render_resource::TextureSampleType::Float {
                filterable: false,
            },
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn storage_entry(binding: u32, read_only: bool) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::COMPUTE,
        ty: BindingType::Buffer {
            ty: BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn storage_texture_entry(binding: u32, format: TextureFormat) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: ShaderStages::COMPUTE,
        ty: BindingType::StorageTexture {
            access: StorageTextureAccess::WriteOnly,
            format,
            view_dimension: TextureViewDimension::D2,
        },
        count: None,
    }
}

/// Number of workgroups needed to cover `items` threads.
pub fn workgroup_count(items: u32, group_size: u32) -> u32 {
    items.div_ceil(group_size.max(1))
}

/// Largest workgroup count allowed in one dimension.
///
/// `maxComputeWorkgroupsPerDimension` is 65535 on every backend this targets.
/// At 256 threads per group that caps a 1D dispatch at 16.7M threads, but the
/// work list holds up to 48M points and the supersampled image buffer more
/// pixels still -- so a naive 1D dispatch is rejected by the API on any real
/// scene, not merely slow.
pub const MAX_WORKGROUPS_PER_DIMENSION: u32 = 65_535;

/// Spreads `groups` workgroups over a 2D grid that respects the per-dimension
/// limit.
///
/// The shader recovers a flat index with `gid.y * grid_width + gid.x`, so
/// `grid_width` is returned alongside and must be passed in the uniforms --
/// the two have to agree or every invocation reads the wrong element.
pub fn dispatch_grid(groups: u32) -> (u32, u32) {
    if groups <= MAX_WORKGROUPS_PER_DIMENSION {
        return (groups, 1);
    }
    let width = MAX_WORKGROUPS_PER_DIMENSION;
    (width, groups.div_ceil(width))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The image buffer must cover every supersampled pixel of every pass.
    ///
    /// Stated as an invariant rather than as a symptom because the failure it
    /// guards against produced no API error at all. The splat and resolve
    /// passes index this buffer arithmetically, and wgpu compiles a storage
    /// index as `Restrict` (clamped to the last element) or, where the device
    /// reports `robustBufferAccess2`, `Unchecked`. So a buffer sized for a
    /// smaller window neither traps nor validates: the pixels past the end
    /// fold onto one element, and the frame renders partly correct, partly
    /// constant -- while running FASTER, because the dropped writes are free.
    #[test]
    fn clamped_pass_count_keeps_4k_ultra_inside_a_2gib_binding_limit() {
        let limit_2gib = (1u64 << 31) - 1;
        let pixels_4k_dci = 4096u64 * 2160;
        let passes = clamped_pass_count(32, pixels_4k_dci, limit_2gib, limit_2gib)
            .expect("4K fits at least one pass inside 2 GiB");
        assert!(passes < 32, "4096x2160 x 32 passes exceeds 2 GiB");
        assert!(passes >= 1);
        assert!(
            pixels_4k_dci * u64::from(passes) * 8 <= limit_2gib,
            "clamped image buffer must fit within the binding limit"
        );
    }

    #[test]
    fn clamped_pass_count_returns_none_when_even_one_pass_exceeds_limit() {
        let limit_128mib = 128u64 * 1024 * 1024;
        // 3840x2160 at 150% render scale: 5760x3240 = 18,662,400 pixels = 149,299,200 B for 1 pass.
        let pixels_4k_150 = 5760u64 * 3240;
        assert_eq!(
            clamped_pass_count(16, pixels_4k_150, limit_128mib, limit_128mib),
            None,
            "zero-fit viewports must report None instead of forcing an oversized 1-pass allocation"
        );
    }

    #[test]
    fn negotiate_capacities_clamps_both_gaussians_and_billboards_to_device_limits() {
        let settings = SplatSettings::default().with_budget_mib(6_144);
        let limit_2gib = (1u64 << 31) - 1;
        let (gaussians, billboards, max_points) =
            negotiate_capacities(&settings, limit_2gib, limit_2gib);
        let gaussian_bytes =
            (u64::from(gaussians) * u64::from(BYTES_PER_GAUSSIAN)).next_multiple_of(4);
        assert!(gaussian_bytes <= limit_2gib);
        assert!(
            u64::from(billboards) * std::mem::size_of::<BillboardInstance>() as u64 <= limit_2gib
        );
        assert!(u64::from(max_points) * 4 <= limit_2gib);
    }

    #[test]
    fn the_image_buffer_must_cover_every_pass_of_every_pixel() {
        let required_elements = |size: (u32, u32), ss: u32, passes: u32| -> u64 {
            u64::from(size.0 * ss) * u64::from(size.1 * ss) * u64::from(passes)
        };

        // Sized once at startup for the default window, then enlarged.
        let allocated = required_elements((1600, 1000), 1, 8);
        let needed = required_elements((1920, 1200), 1, 8);

        assert!(
            needed > allocated,
            "a larger window must need a larger buffer, or this proves nothing"
        );
        // What `resize_image` has to restore. Before it existed the buffer
        // stayed at `allocated` for the life of the process.
        assert!(
            allocated < needed,
            "the startup allocation cannot serve the larger window"
        );

        // Supersampling multiplies the same way, and is the other input that
        // can outgrow a fixed allocation.
        assert_eq!(
            required_elements((1600, 1000), 2, 8),
            allocated * 4,
            "ss=2 quadruples the pixel count"
        );
    }

    /// The counters buffer must be big enough for every slot the WGSL indexes.
    ///
    /// Indexing past the end of a storage buffer produces no error -- wgpu
    /// compiles it as `Restrict` or `Unchecked` -- so a shader that reached for
    /// a slot the buffer lacks would silently read another counter's value and
    /// thin the frame by a nonsense ratio.
    #[test]
    fn the_counter_buffer_holds_every_slot_the_shader_uses() {
        const SHADER: &str = include_str!("shaders/splat.wgsl");

        let highest = SHADER
            .match_indices("counters[")
            .filter_map(|(at, _)| {
                SHADER[at + "counters[".len()..]
                    .split(']')
                    .next()?
                    .parse::<usize>()
                    .ok()
            })
            .max()
            .expect("the shader indexes the counters buffer");

        assert!(
            highest < COUNTER_SLOTS,
            "splat.wgsl reads counters[{highest}] but the buffer holds only \
             {COUNTER_SLOTS} slots"
        );
    }

    /// The resolve must average only the frontmost BILLBOARD in a pixel, and
    /// it must identify it by tag rather than by depth.
    ///
    /// Stochastic splatting means a near billboard wins only some of the
    /// passes over a pixel; the rest are won by whatever sits behind it. The
    /// resolve used to average every sample that landed, so the result was the
    /// near image blended with the far one -- a billboard that looks
    /// see-through, on pixels that were never empty. No hole fill can repair
    /// that, which is why widening the fill radius changed nothing.
    ///
    /// The first fix rejected samples beyond a relative DEPTH tolerance, and
    /// that cannot be made to work: a billboard tilted away from the camera
    /// spans up to its own 6.6-unit diagonal in depth, which is more than the
    /// 6.0-unit gap to its neighbour. Every threshold either merges two images
    /// or splits one, and splitting one discards its own samples -- the
    /// middle-distance fizzle. This pins the tag scheme that replaced it.
    #[test]
    fn the_resolve_keeps_one_billboard_whole_and_excludes_the_others() {
        const TAG_BITS: u32 = 8;
        const TAG_MAX: u32 = (1 << TAG_BITS) - 1;

        // Mirrors `hash32` in common.wgsl.
        let hash32 = |mut x: u32| -> u32 {
            x ^= x >> 16;
            x = x.wrapping_mul(0x7feb_352d);
            x ^= x >> 15;
            x = x.wrapping_mul(0x846c_a68b);
            x ^= x >> 16;
            x
        };
        let tag = |billboard: u32| hash32(billboard) & TAG_MAX;

        // A pixel where a TILTED near billboard wins 15 of 16 passes. Its own
        // samples span a wide depth range -- that is what tilt means -- while
        // the far billboard behind it wins the last pass.
        //
        // (billboard, depth, colour). Near is white, far is black, so any
        // bleed shows up directly in the average.
        let mut samples: Vec<(u32, f32, f32)> = (0..15)
            .map(|i| (7_u32, 0.200 + i as f32 * 0.004, 1.0_f32))
            .collect();
        samples.push((9, 0.260, 0.0));

        let nearest = samples
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("samples exist");
        let nearest_tag = tag(nearest.0);

        let front: Vec<f32> = samples
            .iter()
            .filter(|(billboard, _, _)| tag(*billboard) == nearest_tag)
            .map(|(_, _, colour)| *colour)
            .collect();
        assert_eq!(
            front.len(),
            15,
            "every sample of the frontmost billboard must survive, however \
             much depth its tilt spans"
        );
        assert_eq!(
            front.iter().sum::<f32>() / front.len() as f32,
            1.0,
            "the near billboard resolves opaque, with no bleed from behind"
        );

        // The depth rule this replaced would have split that same billboard:
        // its own samples span 0.056, far beyond any tolerance narrow enough
        // to exclude the other image at 0.260.
        let own_span = samples[14].1 - samples[0].1;
        let gap_to_other = samples[15].1 - samples[14].1;
        assert!(
            own_span > gap_to_other,
            "this test only means something when one billboard spans MORE \
             depth than the gap to the next: {own_span} vs {gap_to_other}"
        );

        // And the tags must actually differ, or the filter proves nothing.
        assert_ne!(
            tag(7),
            tag(9),
            "these two billboards must tag differently for this case to be a \
             test; if they collide, pick another pair"
        );
    }

    /// The 64-bit pixel's fields must tile it exactly, without overlap.
    ///
    /// Depth, billboard tag, tiebreak and three colour channels share one u64,
    /// and the packing is done by shifts in the shader. An overlap would not
    /// fail: it would corrupt the field below it, so a billboard tag bleeding
    /// into the tiebreak would quietly bias which sample wins. The tag was
    /// carved out of the tiebreak's 12 bits, which is exactly the kind of
    /// change that can go wrong by one.
    #[test]
    fn the_packed_pixel_fields_do_not_overlap() {
        const COMMON: &str = include_str!("shaders/common.wgsl");

        let constant = |name: &str| -> u32 {
            let at = COMMON
                .find(&format!("const {name}: u32 = "))
                .unwrap_or_else(|| panic!("common.wgsl declares {name}"));
            // `const NAME: u32 = 268435455u;  // a comment` -- take the
            // digits and stop at the `u` suffix.
            let value = COMMON[at..]
                .split_once("= ")
                .expect("constant has a value")
                .1;
            value
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap_or_else(|_| panic!("{name} is a decimal literal, got {value:.20}"))
        };

        let depth_shift = constant("DEPTH_SHIFT");
        let depth_bits = constant("DEPTH_BITS");
        let tag_shift = constant("BILLBOARD_TAG_SHIFT");
        let tag_max = constant("BILLBOARD_TAG_MAX");
        let tiebreak_shift = constant("DEPTH_TIEBREAK_SHIFT");
        let tiebreak_max = constant("DEPTH_TIEBREAK_MAX");
        let channel_max = constant("COLOR_CHANNEL_MAX");

        let width = |max: u32| u32::BITS - max.leading_zeros();
        let tag_bits = width(tag_max);
        let tiebreak_bits = width(tiebreak_max);
        let channel_bits = width(channel_max);

        // Every field, as (lowest bit, width), from the top down.
        let fields = [
            ("depth", depth_shift, depth_bits),
            ("billboard tag", tag_shift, tag_bits),
            ("tiebreak", tiebreak_shift, tiebreak_bits),
            ("red", 2 * channel_bits, channel_bits),
            ("green", channel_bits, channel_bits),
            ("blue", 0, channel_bits),
        ];

        assert_eq!(
            depth_shift + depth_bits,
            64,
            "depth must occupy the top of the word, or the atomicMin stops \
             ordering by depth first"
        );

        for pair in fields.windows(2) {
            let (upper_name, upper_shift, _) = pair[0];
            let (lower_name, lower_shift, lower_bits) = pair[1];
            assert_eq!(
                lower_shift + lower_bits,
                upper_shift,
                "{lower_name} must end exactly where {upper_name} begins; \
                 a gap wastes bits and an overlap corrupts {lower_name}"
            );
        }

        let total: u32 = fields.iter().map(|(_, _, bits)| bits).sum();
        assert_eq!(total, 64, "the fields must tile the word exactly");
    }

    /// The hole fill must be gated on ENCLOSURE, not on ring coverage.
    ///
    /// This models the two gates on the coverage masks the GPU actually
    /// produced, because the difference between them is invisible in the hole
    /// COUNT and only shows up in which holes get filled. Measured at 4x zoom
    /// on a real sidecar, the ring-fraction gate rejected 55% of the holes it
    /// existed to fill, and 89% of those were genuinely inside the picture --
    /// a hole in the middle of a CLUSTER has hole neighbours, so a sparse ring
    /// looks exactly like the billboard's edge.
    #[test]
    fn the_fill_gate_distinguishes_a_cluster_from_an_edge() {
        // A 9x9 field: the left half is covered picture, the right half is
        // empty space past the billboard's edge.
        const SIZE: i32 = 9;
        let covered = |x: i32, y: i32| -> bool {
            if !(0..SIZE).contains(&x) || !(0..SIZE).contains(&y) {
                return false;
            }
            // A 3-pixel hole cluster punched into the middle of the picture.
            if (2..=4).contains(&x) && (3..=5).contains(&y) {
                return false;
            }
            x < 6
        };

        // The shader's gate: cover in all four directions within a radius.
        let enclosed = |x: i32, y: i32, max_radius: i32| -> bool {
            [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .iter()
                .all(|(sx, sy)| (1..=max_radius).any(|r| covered(x + sx * r, y + sy * r)))
        };

        // The centre of the cluster: surrounded by picture, so it must fill
        // even though most of its immediate ring is hole.
        let ring_covered = [
            (-1i32, -1i32),
            (0, -1),
            (1, -1),
            (-1, 0),
            (1, 0),
            (-1, 1),
            (0, 1),
            (1, 1),
        ]
        .iter()
        .filter(|(dx, dy)| covered(3 + dx, 4 + dy))
        .count();
        assert!(
            ring_covered < 5,
            "the cluster centre must LOOK like an edge to a ring-fraction \
             gate, or this test proves nothing; {ring_covered} of 8 covered"
        );
        assert!(
            enclosed(3, 4, 8),
            "but it is enclosed by the picture, so it must fill"
        );

        // A pixel just past the billboard's right edge: open space to the
        // right, so it must NOT fill however far the search runs.
        assert!(
            !enclosed(7, 1, 8),
            "a pixel beyond the edge has open space on one side and must stay \
             transparent, or the fill would paint past the image"
        );
    }

    /// The image buffer index must be a bijection with passes innermost.
    ///
    /// Two independent properties, and both matter for a different reason.
    ///
    /// BIJECTION: every (pixel, pass) triple must map to its own slot. A
    /// collision would have two passes of one pixel fight over one atomic, so
    /// the resolve would average a sample set smaller than it counted -- and
    /// nothing would report it, because an in-range index is always a legal
    /// store.
    ///
    /// ORDER: one pixel's passes must be ADJACENT. The resolve loop's inner
    /// iteration is over passes at a fixed pixel, so this is what decides
    /// whether that gather is two cache lines or `pass_count` scattered ones.
    /// The layout was previously inverted, which put the 16 reads for one
    /// output pixel 17.6 MiB apart at 1920x1200.
    #[test]
    fn the_image_buffer_packs_a_pixels_passes_together() {
        const SHADER: &str = include_str!("shaders/splat.wgsl");

        // Mirrors `buffer_index` in the shader. Kept in sync by the assertion
        // below, which reads the real expression out of the WGSL.
        let buffer_index = |x: u32, y: u32, pass: u32, width: u32, passes: u32| -> u32 {
            (y * width + x) * passes + pass
        };

        let body = SHADER
            .split_once("fn buffer_index(")
            .expect("shader declares buffer_index")
            .1
            .split_once('}')
            .expect("the function is closed")
            .0;
        assert!(
            body.contains("pixel * uniforms.pass_count + pass_index"),
            "buffer_index no longer packs passes innermost; this test models a \
             layout the shader does not use: {body}"
        );

        let (width, height, passes) = (7u32, 5u32, 4u32);
        let mut seen = vec![false; (width * height * passes) as usize];
        for y in 0..height {
            for x in 0..width {
                for pass in 0..passes {
                    let index = buffer_index(x, y, pass, width, passes) as usize;
                    assert!(
                        index < seen.len(),
                        "({x},{y},{pass}) maps outside the buffer at {index}"
                    );
                    assert!(!seen[index], "({x},{y},{pass}) collides at slot {index}");
                    seen[index] = true;
                }
            }
        }
        assert!(seen.iter().all(|hit| *hit), "some slot is unreachable");

        // The property the resolve loop actually depends on.
        for pass in 1..passes {
            assert_eq!(
                buffer_index(3, 2, pass, width, passes),
                buffer_index(3, 2, pass - 1, width, passes) + 1,
                "a pixel's consecutive passes must be adjacent"
            );
        }
    }

    /// The image-space clip must agree with the screen-space axes.
    ///
    /// Both are built from the same two normals in `splat`, but in different
    /// frames: quad space has y UP (`0.5 - mean.y`) while image space has y
    /// DOWN. Getting the sign wrong does not fail loudly -- it trims the
    /// mirror-image side of every rotated gaussian, which reads as ragged
    /// edges and cost 1.3 dB and 0.4% coverage when it was wrong.
    #[test]
    fn the_image_space_clip_matches_the_screen_axes() {
        let (rotation, scale) = (0.7f64, (0.03f64, 0.05f64));
        let (cos, sin) = (rotation.cos(), rotation.sin());

        // What the shader's clip computes: rotate (sx*ox, -sy*oy) by +rotation.
        let clip = |ox: f64, oy: f64| {
            let (lx, ly) = (scale.0 * ox, -scale.1 * oy);
            (lx * cos - ly * sin, lx * sin + ly * cos)
        };
        // What the projected axes imply, read back into image space. The quad
        // axes are (cos*ex, -sin*ey)*sx and (sin*ex, cos*ey)*sy, and undoing
        // the quad's y flip negates the second component of each.
        let axes = |ox: f64, oy: f64| {
            (
                cos * scale.0 * ox + sin * scale.1 * oy,
                sin * scale.0 * ox - cos * scale.1 * oy,
            )
        };

        for (ox, oy) in [(1.0, 0.0), (0.0, 1.0), (1.0, 1.0), (-2.0, 0.5), (0.3, -1.7)] {
            let (cx, cy) = clip(ox, oy);
            let (ax, ay) = axes(ox, oy);
            assert!(
                (cx - ax).abs() < 1e-12 && (cy - ay).abs() < 1e-12,
                "clip and screen axes disagree at ({ox}, {oy}): \
                 clip ({cx}, {cy}) vs axes ({ax}, {ay})"
            );
        }
    }

    /// The uniform block's field ORDER is an ABI between Rust and WGSL, and
    /// nothing else checks it.
    ///
    /// Both failures this guards against were silent: inserting a field at a
    /// different position on each side made `max_points` read a float and drop
    /// every point, and a field referenced in the shader but never declared
    /// only failed at shader-compile time, far from the edit. Parsing the WGSL
    /// is ugly, but it is the only thing that actually pins the two together.
    #[test]
    fn uniform_field_order_matches_the_shader() {
        const SHADER: &str = include_str!("shaders/splat.wgsl");

        let block = SHADER
            .split_once("struct SplatUniforms {")
            .expect("shader declares SplatUniforms")
            .1
            .split_once('}')
            .expect("the struct is closed")
            .0;

        let shader_fields: Vec<&str> = block
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("//"))
            .filter_map(|line| line.split(':').next())
            .filter(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
            .collect();

        // Mirrors the Rust struct declaration order, minus the tail padding
        // that exists only to satisfy the 16-byte alignment rule.
        let rust_fields = [
            "view",
            "view_projection",
            "projection",
            "buffer_size",
            "output_size",
            "near_plane",
            "far_plane",
            "frame",
            "billboard_count",
            "supersampling_factor",
            "pass_count",
            "max_points_per_gaussian",
            "max_points",
            "dispatch_grid_width",
            "unbiased_sampling",
            "point_density",
            "gaussian_extent",
            "previous_view_projection",
            "inverse_view_projection",
            "history_blend",
            "fill_radius",
            "jitter_pixels",
            "unjittered_view_projection",
            "previous_unjittered_view_projection",
        ];

        assert_eq!(
            shader_fields, rust_fields,
            "SplatUniforms field order differs between splat.wgsl and pipeline.rs; \
             every field after the first difference will be read from the wrong offset"
        );
    }

    #[test]
    fn uniform_block_matches_the_shaders_expected_size() {
        // WGSL rounds a struct containing mat4x4 up to a multiple of 16. A
        // mismatch here shifts every field past the offending one, which reads
        // as a subtly wrong camera rather than as an error.
        let size = std::mem::size_of::<SplatUniforms>();
        assert_eq!(
            size % 16,
            0,
            "uniform block must be 16-byte aligned, got {size}"
        );
        // 7 matrices (448) + 2 uvec2 (16) + 11 scalars + 1 pad (48) +
        // history_blend + fill_radius + jitter_pixels (16).
        assert_eq!(size, 528);
    }

    #[test]
    fn billboard_instance_matches_the_shader_layout() {
        let size = std::mem::size_of::<BillboardInstance>();
        // mat4x4 (64) + 2 u32 (8) + vec2 (8) = 80, already 16-aligned.
        assert_eq!(size, 80);
        assert_eq!(size % 16, 0);
    }

    #[test]
    fn a_large_dispatch_is_spread_across_two_dimensions() {
        // A 1D dispatch past 65535 groups is rejected outright by the API, so
        // this is a hard correctness bound, not a tuning choice.
        let (x, y) = dispatch_grid(250_000);
        assert!(x <= MAX_WORKGROUPS_PER_DIMENSION);
        assert!(y <= MAX_WORKGROUPS_PER_DIMENSION);
        assert!(
            x as u64 * y as u64 >= 250_000,
            "the grid must still cover every group"
        );
    }

    #[test]
    fn a_small_dispatch_stays_one_dimensional() {
        assert_eq!(dispatch_grid(1_000), (1_000, 1));
        assert_eq!(
            dispatch_grid(MAX_WORKGROUPS_PER_DIMENSION),
            (MAX_WORKGROUPS_PER_DIMENSION, 1)
        );
    }

    #[test]
    fn the_grid_never_drops_the_last_partial_row() {
        let groups = MAX_WORKGROUPS_PER_DIMENSION + 1;
        let (x, y) = dispatch_grid(groups);
        assert!(x as u64 * y as u64 >= u64::from(groups));
    }

    #[test]
    fn workgroup_counts_round_up_and_never_drop_work() {
        assert_eq!(workgroup_count(0, 256), 0);
        assert_eq!(workgroup_count(1, 256), 1);
        assert_eq!(workgroup_count(256, 256), 1);
        // The off-by-one that would silently skip the last few gaussians.
        assert_eq!(workgroup_count(257, 256), 2);
        assert_eq!(
            workgroup_count(u32::MAX, 256),
            (u32::MAX as u64).div_ceil(256) as u32
        );
    }

    #[test]
    fn the_gaussian_buffer_never_exceeds_a_single_binding() {
        // This crashed the renderer at startup. The device reports an ODD
        // limit (2^31 - 1), and the buffer size is word-aligned UP after the
        // capacity is chosen, so a capacity that just fits became one byte too
        // large and `create_bind_group` rejected it. Only reproduces on a
        // device whose limit is not a multiple of 4 AND whose budget actually
        // reaches it, which is why it survived every unit test and appeared
        // only in a real run.
        for max_binding in [
            2_147_483_647_u64, // the real reported limit
            2_147_483_648,
            1_073_741_823,
            128 * 1024 * 1024 + 1,
            17,
            0,
        ] {
            let capacity = gaussian_capacity_for_binding_limit(u32::MAX, max_binding);
            let bytes = (u64::from(capacity) * u64::from(BYTES_PER_GAUSSIAN)).next_multiple_of(4);
            assert!(
                bytes <= max_binding,
                "a {max_binding}-byte limit yielded a {bytes}-byte buffer \
                 ({capacity} gaussians) once word-aligned"
            );
        }
    }

    #[test]
    fn a_budget_under_the_binding_limit_is_left_alone() {
        // The clamp must only ever cut; silently shrinking a budget that fits
        // would cost resident images for no reason.
        let requested = 1_000_000;
        assert_eq!(
            gaussian_capacity_for_binding_limit(requested, 2_147_483_647),
            requested
        );
    }
}
