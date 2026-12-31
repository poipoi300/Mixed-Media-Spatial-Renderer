//! Account at the allocator boundary. Every wgpu allocation, including video
//! frames, previews, window captures and textures awaiting GPU retirement,
//! passes through the same device counters. Producers must not add their own
//! copies of these charges.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bevy::{
    camera::NormalizedRenderTarget,
    core_pipeline::prepass::ViewPrepassTextures,
    prelude::*,
    render::{
        camera::ExtractedCamera,
        render_asset::RenderAssets,
        render_resource::Texture,
        renderer::RenderDevice,
        texture::GpuImage,
        view::{ViewDepthTexture, ViewTarget},
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
    },
};
use spatial_viewer_ui::{
    DEFAULT_TEXTURE_BUDGET_MIB, MAX_TEXTURE_BUDGET_MIB, MIN_TEXTURE_BUDGET_MIB,
    TEXTURE_BUDGET_STEP_MIB,
};

/// wgpu-hal 27 with MemoryHints::MemoryUsage uses gpu-alloc's buddy
/// allocator below 8 MiB on Vulkan. Its power-of-two tail belongs to the
/// picture, so it disappears when the picture is evicted. Leaving it in
/// persistent other use can consume an entire smaller slider budget.
/// Device-specific alignment beyond this reservation stays in the ledger.
pub(crate) fn picture_charge(backend: Option<wgpu_types::Backend>, payload: usize) -> usize {
    if backend == Some(wgpu_types::Backend::Vulkan) && (1..(8 << 20)).contains(&payload) {
        payload.next_power_of_two()
    } else {
        payload
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Allocation {
    pub used: usize,
    pub fixed: usize,
    other: usize,
}

impl Allocation {
    pub(crate) fn budget_for(self, limit: usize) -> usize {
        limit.saturating_sub(self.other)
    }
}

// Extraction can lose a Hero one frame before its asset is removed. Bevy
// pipelines one main frame with rendering and requests two frames in flight.
// Eight render samples cover that overlap and several more for wgpu to
// retire the last submission and its uploads. This is not a fence guarantee:
// outstanding references, a stalled queue or a retained staging pool can
// live longer, in which case they really do consume the persistent budget.
const HISTORY: usize = 8;

#[derive(Default)]
pub(crate) struct AllocationHistory {
    other: Option<[usize; HISTORY]>,
    next: usize,
}

impl AllocationHistory {
    pub(crate) fn sample(
        &mut self,
        allocated: usize,
        targets: usize,
        driver: usize,
        pictures: usize,
        video_workspace: usize,
    ) -> Allocation {
        let used = allocated.saturating_sub(targets);
        // The scheduler reserves the converter buffers and spare array
        // layers alongside Hero textures. Credit them exactly once.
        let other = used.saturating_sub(pictures.saturating_add(video_workspace));
        let samples = self.other.get_or_insert([other; HISTORY]);
        samples[self.next] = other;
        self.next = (self.next + 1) % HISTORY;
        // Filter only the remainder. Filtering used and pictures separately
        // would charge evicted pictures a second time until the driver frees them.
        Allocation {
            used,
            fixed: allocated.max(driver) - used,
            other: *samples.iter().min().unwrap(),
        }
    }
}

#[derive(Resource, Default, Clone)]
pub(crate) struct TextureLedger(Arc<Mutex<Option<Allocation>>>);

impl TextureLedger {
    #[cfg(test)]
    pub(crate) fn for_test(snapshot: Allocation) -> Self {
        Self(Arc::new(Mutex::new(Some(snapshot))))
    }

    pub(crate) fn snapshot(&self) -> Option<Allocation> {
        *self.0.lock().unwrap()
    }
}

pub(super) fn install(app: &mut App) {
    let ledger = TextureLedger::default();
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render
            .insert_resource(ledger.clone())
            .init_resource::<HeroImages>()
            .add_systems(ExtractSchedule, extract_hero_images)
            .add_systems(Render, record_allocations.in_set(RenderSystems::Cleanup));
        app.insert_resource(ledger);
    }
}

/// Only asset IDs and the bytes the scheduler reserves for them cross worlds.
/// Checking the prepared GPU assets at cleanup excludes not-yet-uploaded images.
#[derive(Resource, Default)]
struct HeroImages(Vec<(AssetId<Image>, usize)>);

fn extract_hero_images(
    state: Extract<Option<Res<crate::image_loading::ImageLoadingState>>>,
    mut heroes: ResMut<HeroImages>,
) {
    heroes.0.clear();
    if let Some(state) = state.as_deref() {
        heroes.0.extend(state.hero_image_charges());
    }
}

type ViewAttachments<'a> = (
    &'a ViewTarget,
    Option<&'a ViewDepthTexture>,
    Option<&'a ViewPrepassTextures>,
    Option<&'a ExtractedCamera>,
);

fn allocated_bytes(device: &RenderDevice) -> usize {
    let hal = device.wgpu_device().get_internal_counters().hal;
    let bytes = |c: &wgpu_types::InternalCounter| c.read().max(0) as usize;
    bytes(&hal.texture_memory)
        + bytes(&hal.buffer_memory)
        + bytes(&hal.acceleration_structure_memory)
}

// NGX can allocate through CUDA, outside the Vulkan heap. On Linux use
// the same per-process reading as nvidia-smi, matched to our Vulkan GPU.
#[cfg(all(feature = "dlss", target_os = "linux"))]
fn nvidia_process_usage(device: &RenderDevice) -> Option<usize> {
    use ash::vk;
    use nvml_wrapper::{enums::device::UsedGpuMemory, Nvml};
    use std::sync::OnceLock;

    static DRIVER: OnceLock<Option<Nvml>> = OnceLock::new();
    // SAFETY: The HAL guard keeps the physical device and instance alive.
    // The driver only writes the caller-owned output chain during this call.
    let id = unsafe {
        let selected = device.wgpu_device().as_hal::<wgpu::hal::api::Vulkan>()?;
        let mut ids = vk::PhysicalDeviceIDProperties::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut ids);
        selected
            .shared_instance()
            .raw_instance()
            .get_physical_device_properties2(selected.raw_physical_device(), &mut props);
        if props.properties.vendor_id != 0x10de {
            return None;
        }
        uuid::Uuid::from_bytes(ids.device_uuid)
    };
    let driver = DRIVER.get_or_init(|| Nvml::init().ok()).as_ref()?;
    let gpu = driver.device_by_uuid(format!("GPU-{id}")).ok()?;
    let current = gpu
        .running_graphics_processes()
        .ok()?
        .into_iter()
        .find(|p| p.pid == std::process::id())?;
    match current.used_gpu_memory {
        UsedGpuMemory::Used(bytes) => usize::try_from(bytes).ok(),
        UsedGpuMemory::Unavailable => None,
    }
}

fn process_usage(device: &RenderDevice) -> Option<usize> {
    #[cfg(all(feature = "dlss", target_os = "linux"))]
    if let Some(usage) = nvidia_process_usage(device) {
        return Some(usage);
    }
    device_memory(device).map(|(usage, _)| usage)
}

#[derive(Default)]
struct DriverSample {
    external: usize,
    started: Option<Instant>,
    pending: Option<bevy::tasks::Task<usize>>,
}

impl DriverSample {
    // Loading a driver library and enumerating processes can stall. Never
    // wait on either in the render loop, or hold up the allocator ledger.
    fn refresh(&mut self, device: &RenderDevice) -> usize {
        if let Some(task) = &mut self.pending {
            if let Some(bytes) =
                futures_lite::future::block_on(futures_lite::future::poll_once(task))
            {
                self.external = bytes;
                self.pending = None;
            }
        }
        if self.pending.is_none()
            && self
                .started
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            let device = device.clone();
            self.started = Some(Instant::now());
            self.pending = Some(bevy::tasks::IoTaskPool::get().spawn(async move {
                process_usage(&device)
                    .unwrap_or(0)
                    .saturating_sub(allocated_bytes(&device))
            }));
        }
        self.external
    }
}

/// The device reports actual block sizes, including padding, every mip and
/// layer, upload buffers and allocations whose handles have already gone away.
/// Only named view attachments are exempt. Other new resources are charged by
/// default, even when created directly by a plugin.
fn record_allocations(
    device: Res<RenderDevice>,
    ledger: Res<TextureLedger>,
    heroes: Res<HeroImages>,
    video: Option<Res<crate::video_texture::ExtractedVideoFrames>>,
    atlas: Option<Res<crate::base_atlas::BaseAtlasGpuState>>,
    views: Query<ViewAttachments<'_>>,
    images: Res<RenderAssets<GpuImage>>,
    splat_targets: Option<Res<crate::splat::SplatTextures>>,
    splats: Option<Res<crate::splat::SplatRenderResources>>,
    mut seen: Local<std::collections::HashSet<bevy::render::render_resource::TextureId>>,
    mut driver: Local<DriverSample>,
    mut history: Local<AllocationHistory>,
) {
    let allocated = allocated_bytes(&device);
    if allocated == 0 {
        return;
    }
    seen.clear();
    let mut targets = splats
        .as_deref()
        .map_or(0, crate::splat::SplatRenderResources::target_bytes);
    let mut count = |texture: &Texture| {
        if seen.insert(texture.id()) {
            let size = texture.size();
            targets += size.width as usize
                * size.height as usize
                * size.depth_or_array_layers as usize
                * texture.sample_count() as usize
                * texture.format().block_copy_size(None).unwrap_or(4) as usize;
        }
    };
    for (view, depth, prepass, camera) in &views {
        count(view.main_texture());
        count(view.main_texture_other());
        if let Some(msaa) = view.sampled_main_texture() {
            count(msaa);
        }
        if let Some(depth) = depth {
            count(&depth.texture);
        }
        if let Some(prepass) = prepass {
            for attachment in [
                &prepass.depth,
                &prepass.normal,
                &prepass.motion_vectors,
                &prepass.deferred,
                &prepass.deferred_lighting_pass_id,
            ]
            .into_iter()
            .flatten()
            {
                count(&attachment.texture.texture);
            }
        }
        if let Some(NormalizedRenderTarget::Image(target)) = camera.and_then(|c| c.target.as_ref())
        {
            if let Some(image) = images.get(&target.handle) {
                count(&image.texture);
            }
        }
    }
    if let Some(splat) = splat_targets {
        for handle in [
            &splat.color,
            &splat.depth,
            &splat.history_color,
            &splat.history_depth,
            &splat.motion,
        ]
        .into_iter()
        .chain(splat.upscaled.iter())
        {
            if let Some(image) = images.get(handle) {
                count(&image.texture);
            }
        }
    }
    // Match the scheduler's reservations at this render boundary. Padding,
    // upload buffers and storage still retiring stay charged in the remainder.
    let mut pictures = atlas.as_deref().map_or(0, |a| a.picture_bytes());
    for &(id, bytes) in &heroes.0 {
        if let Some(image) = images.get(id) {
            if seen.insert(image.texture.id()) {
                pictures += bytes;
            }
        }
    }
    // Native DLSS and driver allocations live outside wgpu. Cache only the
    // difference so an eviction immediately reduces the displayed total.
    let total = allocated + driver.refresh(&device);
    *ledger.0.lock().unwrap() = Some(history.sample(
        allocated,
        targets,
        total,
        pictures,
        video.as_deref().map_or(0, |v| v.workspace_bytes),
    ));
}

/// Vulkan exposes this process's usage and its available budget per heap.
/// Do not subtract global usage or other applications' allocations again.
#[cfg(feature = "dlss")]
fn device_memory(device: &RenderDevice) -> Option<(usize, usize)> {
    use ash::vk;
    // SAFETY: the read-only query uses the selected device's own instance,
    // the HAL guard keeps it alive, and both output structs live through it.
    unsafe {
        let vk_device = device.wgpu_device().as_hal::<wgpu::hal::api::Vulkan>()?;
        if !vk_device
            .enabled_device_extensions()
            .contains(&ash::ext::memory_budget::NAME)
        {
            return None;
        }
        let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
        vk_device
            .shared_instance()
            .raw_instance()
            .get_physical_device_memory_properties2(vk_device.raw_physical_device(), &mut props);
        let memory = props.memory_properties;
        let mut used = 0;
        let mut limit = 0;
        for (i, heap) in memory.memory_heaps[..memory.memory_heap_count as usize]
            .iter()
            .enumerate()
        {
            if heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL) {
                used += budget.heap_usage[i] as usize;
                limit += budget.heap_budget[i] as usize;
            }
        }
        (limit > 0).then_some((used, limit.saturating_sub(used)))
    }
}

#[cfg(not(feature = "dlss"))]
fn device_memory(_: &RenderDevice) -> Option<(usize, usize)> {
    None
}

pub(crate) fn default_budget_mib(device: Option<&RenderDevice>) -> u32 {
    budget_from_free(device.and_then(device_memory).map(|(_, free)| free))
}

fn budget_from_free(free: Option<usize>) -> u32 {
    // Leave half the driver's available budget for the scene, other GPU
    // workloads and allocation spikes. Round down to the slider's step.
    free.map_or(DEFAULT_TEXTURE_BUDGET_MIB, |bytes| {
        ((bytes >> 21) as u32 / TEXTURE_BUDGET_STEP_MIB * TEXTURE_BUDGET_STEP_MIB)
            .clamp(MIN_TEXTURE_BUDGET_MIB, MAX_TEXTURE_BUDGET_MIB)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_vulkan_suballocations_reserve_power_of_two_blocks() {
        use wgpu_types::Backend;
        let mb = 1 << 20;
        for (bytes, block) in [
            (0, 0),
            (mb, mb),
            (mb + 1, 2 * mb),
            (8 * mb, 8 * mb),
            (9 * mb, 9 * mb),
        ] {
            assert_eq!(picture_charge(Some(Backend::Vulkan), bytes), block);
            assert_eq!(picture_charge(Some(Backend::Dx12), bytes), bytes);
        }
    }

    #[test]
    fn shared_video_workspace_is_charged_once_alongside_hero_layers() {
        let hero_layers = 300;
        let workspace = 120;
        let other = 80;
        let allocated = hero_layers + workspace + other;
        let snapshot =
            AllocationHistory::default().sample(allocated, 0, allocated, hero_layers, workspace);
        let available = snapshot.budget_for(allocated);
        assert_eq!(available, hero_layers + workspace);
        assert_eq!(snapshot.used, allocated);
    }

    #[test]
    fn device_usage_is_live_but_only_persistent_allocations_reduce_room() {
        let mut history = AllocationHistory::default();
        let first = history.sample(700, 100, 850, 400, 0);
        assert_eq!(first.budget_for(800), 600);
        assert_eq!(first.budget_for(100), 0);
        assert_eq!((first.used, first.fixed), (600, 250));

        for _ in 1..8 {
            let retiring = history.sample(750, 100, 900, 300, 0);
            assert_eq!((retiring.used, retiring.fixed), (650, 250));
            assert_eq!(retiring.budget_for(800), 600);
        }
        assert_eq!(history.sample(750, 100, 900, 300, 0).budget_for(800), 450);
        assert_eq!(history.sample(400, 100, 600, 300, 0).budget_for(800), 800);
    }

    #[cfg(feature = "dlss")]
    #[test]
    #[ignore = "needs a Vulkan RTX device with VK_EXT_memory_budget and the DLSS SDK"]
    fn large_picture_allocations_match_the_driver_and_retire() {
        use bevy::render::settings::{Backends, RenderCreation};
        use wgpu::{Extent3d, TextureDescriptor, TextureDimension, TextureFormat, TextureUsages};

        bevy::tasks::ComputeTaskPool::get_or_init(bevy::tasks::TaskPool::new);
        let (RenderCreation::Manual(resources), _) =
            crate::splat::dlss::create_render_device(Backends::VULKAN)
        else {
            panic!("requires the RTX device");
        };
        let device = &resources.0;
        let gpu = device.wgpu_device();
        let sample = || {
            gpu.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            (allocated_bytes(device), process_usage(device).unwrap())
        };
        let (before, driver_before) = sample();
        let pictures: Vec<_> = (0..16)
            .map(|_| {
                gpu.create_texture(&TextureDescriptor {
                    label: Some("picture allocation regression"),
                    size: Extent3d {
                        width: 4096,
                        height: 3072,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 13,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format: TextureFormat::Bc7RgbaUnormSrgb,
                    usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            })
            .collect();
        let (allocated, driver) = sample();
        let delta = allocated - before;
        let driver_delta = driver - driver_before;
        // 16 MiB plus mip-tail alignment per picture. A doubled allocation
        // would consume 32 MiB and halve the number of pictures that fit.
        assert!((16 * (16 << 20)..16 * (18 << 20)).contains(&delta));
        assert!(
            delta.abs_diff(driver_delta) <= driver_delta / 20,
            "{delta} vs {driver_delta}"
        );
        drop(pictures);
        assert_eq!(sample().0, before);
    }

    #[test]
    fn automatic_budget_tracks_free_bytes_in_slider_steps() {
        assert_eq!(budget_from_free(None), 6144);
        assert_eq!(budget_from_free(Some(8310 << 20)), 4096);
        assert_eq!(budget_from_free(Some(600 << 20)), 512);
        assert_eq!(budget_from_free(Some(64 << 30)), MAX_TEXTURE_BUDGET_MIB);
    }
}
