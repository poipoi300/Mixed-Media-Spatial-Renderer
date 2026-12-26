//! Videos of the same size share an array texture. Each billboard holds a
//! stable one-layer view. Only layers with a new frame participate in a
//! dispatch, so paused videos keep their previous pixels and mip chain.
use crate::{
    media_decode::hero_mip_level_count,
    video_frame::{Frame, Planes},
};
use bevy::math::UVec2;
use bevy::prelude::{AssetId, Image};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
};
use wgpu::{
    util::{BufferInitDescriptor, DeviceExt},
    *,
};

pub const SRGB: TextureFormat = TextureFormat::Rgba8UnormSrgb;

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    src: [u32; 2],
    dst: [u32; 2],
    planes: Planes,
    stride_words: u32,
    _pad: u32,
}

/// A lack of view formats alone rules out sRGB sampling of the storage
/// texture. Check the adapter and the limits enabled on the logical device.
pub fn storage_limit(
    flags: DownlevelFlags,
    usages: TextureUsages,
    limits: &Limits,
) -> Option<usize> {
    if !flags.contains(DownlevelFlags::VIEW_FORMATS | DownlevelFlags::COMPUTE_SHADERS)
        || !usages.contains(TextureUsages::STORAGE_BINDING)
        || limits.max_storage_textures_per_shader_stage == 0
        || limits.max_storage_buffers_per_shader_stage < 2
        || limits.max_compute_workgroup_storage_size < 336 * 16
        || limits.max_compute_invocations_per_workgroup < 64
        || limits.max_compute_workgroup_size_x < 8
        || limits.max_compute_workgroup_size_y < 8
        || limits.max_storage_buffer_binding_size < 16 * 1024 * 1024
    {
        return None;
    }
    Some(
        limits
            .max_buffer_size
            .min(u64::from(limits.max_storage_buffer_binding_size)) as usize,
    )
}

pub fn cpu_texture(device: &Device, size: UVec2) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some("CPU video"),
        size: Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: 1,
        },
        mip_level_count: hero_mip_level_count(size.x, size.y),
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: SRGB,
        usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST | TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

pub fn write_cpu_mips(queue: &Queue, texture: &Texture, mut bytes: &[u8]) {
    for mip_level in 0..texture.mip_level_count() {
        let size = texture
            .size()
            .mip_level_size(mip_level, TextureDimension::D2);
        let (pixels, rest) = bytes.split_at((size.width * size.height * 4) as usize);
        queue.write_texture(
            TexelCopyTextureInfo {
                mip_level,
                ..texture.as_image_copy()
            },
            pixels,
            TexelCopyBufferLayout {
                bytes_per_row: Some(size.width * 4),
                ..Default::default()
            },
            size,
        );
        bytes = rest;
    }
}

fn texture(device: &Device, size: UVec2, layers: u32) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some("video"),
        size: Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: layers,
        },
        mip_level_count: hero_mip_level_count(size.x, size.y),
        sample_count: 1,
        dimension: TextureDimension::D2,
        format: TextureFormat::Rgba8Unorm,
        usage: TextureUsages::TEXTURE_BINDING
            | TextureUsages::STORAGE_BINDING
            | TextureUsages::COPY_SRC,
        view_formats: &[SRGB],
    })
}

pub fn sampled(texture: &Texture, layer: u32) -> TextureView {
    texture.create_view(&TextureViewDescriptor {
        format: Some(SRGB),
        dimension: Some(TextureViewDimension::D2),
        base_array_layer: layer,
        array_layer_count: Some(1),
        usage: Some(TextureUsages::TEXTURE_BINDING),
        ..Default::default()
    })
}

fn previous_mip(texture: &Texture, level: u32) -> TextureView {
    texture.create_view(&TextureViewDescriptor {
        format: Some(TextureFormat::Rgba8Unorm),
        dimension: Some(TextureViewDimension::D2Array),
        base_mip_level: level,
        mip_level_count: Some(1),
        usage: Some(TextureUsages::TEXTURE_BINDING),
        ..Default::default()
    })
}

type Id = AssetId<Image>;

struct Array {
    texture: Texture,
    size: UVec2,
    layers: Vec<Option<Id>>,
    plans: HashMap<PlanKey, Plan>,
}

pub struct Converter {
    horizontal: ComputePipeline,
    vertical: ComputePipeline,
    empty: TextureView,
    input: Buffer,
    scratch: Buffer,
    arrays: Vec<Array>,
    staging: Vec<Staging>,
}

/// Return a staging buffer to the pool only after the GPU has finished
/// reading it. Pending buffers count towards the workspace as well.
struct Staging {
    buffer: Buffer,
    state: Arc<AtomicU8>,
}

const IN_FLIGHT: u8 = 0;
const MAPPED: u8 = 1;
const FAILED: u8 = 2;

type Plan = Vec<(BindGroup, UVec2, bool)>;
type PlanKey = ([u32; 2], [u32; 10]);

fn plan_key(frame: &Frame) -> PlanKey {
    // The effective source description is exactly what the shader reads,
    // including the bits of the matrix coefficients and chroma offsets.
    (frame.source.to_array(), bytemuck::cast(frame.planes))
}

fn buffer(device: &Device, size: u64) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some("video workspace"),
        size,
        usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

impl Converter {
    pub fn new(device: &Device) -> Self {
        let module = device.create_shader_module(include_wgsl!("video.wgsl"));
        let build = |name| {
            device.create_compute_pipeline(&ComputePipelineDescriptor {
                label: Some(name),
                layout: None,
                module: &module,
                entry_point: Some(name),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        Self {
            horizontal: build("horizontal"),
            vertical: build("vertical"),
            empty: previous_mip(&texture(device, UVec2::ONE, 1), 0),
            input: buffer(device, 4),
            scratch: buffer(device, 16),
            arrays: Vec::new(),
            staging: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.arrays.is_empty()
    }

    pub fn retain(&mut self, alive: impl Fn(Id) -> bool) {
        self.arrays.retain_mut(|array| {
            for id in &mut array.layers {
                if id.is_some_and(|id| !alive(id)) {
                    *id = None;
                }
            }
            array.layers.iter().any(Option::is_some)
        });
    }

    pub fn workspace_bytes(&self) -> usize {
        // Each live layer is charged by the billboard. Empty layers still
        // occupy VRAM until reused or the last billboard releases the array.
        let mut bytes = (self.input.size() + self.scratch.size()) as usize;
        bytes += self
            .staging
            .iter()
            .map(|s| s.buffer.size() as usize)
            .sum::<usize>();
        for array in &self.arrays {
            let unused = array.layers.iter().filter(|id| id.is_none()).count();
            bytes += unused
                * crate::media_decode::BillboardTextureFormat::Rgba8
                    .surface_bytes(array.size.x, array.size.y);
        }
        bytes
    }

    /// Keep a single stream exact. When more streams of the same size
    /// arrive on different ticks, grow in groups so they can still share
    /// dispatches. Spare layers are charged in workspace_bytes.
    pub fn allocate(
        &mut self,
        device: &Device,
        missing: &mut [(Id, UVec2)],
        mut publish: impl FnMut(Id, &Texture, u32),
    ) {
        missing.sort_unstable_by_key(|(_, size)| size.to_array());
        for group in missing.chunk_by(|a, b| a.1 == b.1) {
            let size = group[0].1;
            let mut items = group.iter();
            let mut existing = 0;
            for array in self.arrays.iter_mut().filter(|a| a.size == size) {
                existing += array.layers.len();
                for (layer, slot) in array.layers.iter_mut().enumerate() {
                    if slot.is_none() {
                        let Some(&(id, _)) = items.next() else { break };
                        *slot = Some(id);
                        publish(id, &array.texture, layer as u32);
                    }
                }
                if items.len() == 0 {
                    break;
                }
            }
            // Bound the memory tied to one surviving layer of a large array.
            let bytes =
                crate::media_decode::BillboardTextureFormat::Rgba8.surface_bytes(size.x, size.y);
            let capacity = (16 * 1024 * 1024 / bytes).clamp(1, 64);
            for chunk in items.as_slice().chunks(capacity) {
                // Fourfold growth keeps 60 staggered previews in four
                // arrays (1 + 3 + 12 + 48), even with a cold start.
                let count = chunk.len().max((3 * existing).min(capacity));
                let texture = texture(device, size, count as u32);
                let mut layers = vec![None; count];
                for (i, &(id, _)) in chunk.iter().enumerate() {
                    publish(id, &texture, i as u32);
                    layers[i] = Some(id);
                }
                self.arrays.push(Array {
                    texture,
                    size,
                    layers,
                    plans: HashMap::new(),
                });
            }
        }
    }

    pub fn encode(
        &mut self,
        device: &Device,
        encoder: &mut CommandEncoder,
        frames: &HashMap<Id, &Frame>,
    ) {
        let mut active = Vec::new();
        for index in 0..self.arrays.len() {
            active.clear();
            for (layer, id) in self.arrays[index].layers.iter().enumerate() {
                if let Some(&frame) = id.as_ref().and_then(|id| frames.get(id)) {
                    active.push((layer as u32, frame));
                }
            }
            active.sort_unstable_by_key(|(_, frame)| plan_key(frame));
            let array = &mut self.arrays[index];
            // A file can change geometry arbitrarily often. Keep only the
            // plans in use once the plan count exceeds the layer count.
            if array.plans.len() > array.layers.len() && !active.is_empty() {
                array.plans.retain(|key, _| {
                    active
                        .binary_search_by_key(key, |(_, f)| plan_key(f))
                        .is_ok()
                });
            }
            for group in active.chunk_by(|a, b| plan_key(a.1) == plan_key(b.1)) {
                let frame = group[0].1;
                let scratch = if frame.source == frame.size {
                    0
                } else {
                    frame.source.y as usize * frame.size.x as usize * 16
                };
                // Bound shared staging even for very large or tall sources.
                let count = (16 * 1024 * 1024 / scratch.max(frame.upload_bytes())).max(1);
                for batch in group.chunks(count) {
                    self.encode_batch(device, encoder, index, batch, scratch);
                }
            }
        }
        // Unused slots are surplus after a change of size or stream count.
        self.staging
            .retain(|s| s.state.load(Ordering::Acquire) == IN_FLIGHT);
    }

    fn encode_batch(
        &mut self,
        device: &Device,
        encoder: &mut CommandEncoder,
        index: usize,
        batch: &[(u32, &Frame)],
        scratch: usize,
    ) {
        let frame = batch[0].1;
        let stride = frame.upload_bytes();
        let length = (stride * batch.len()) as u64;
        let slot = self
            .staging
            .iter()
            .filter(|s| s.buffer.size() >= length && s.state.load(Ordering::Acquire) == MAPPED)
            .min_by_key(|s| s.buffer.size());
        let slot = match slot {
            Some(slot) => slot,
            None => {
                self.staging.push(Staging {
                    buffer: device.create_buffer(&BufferDescriptor {
                        label: Some("video staging"),
                        size: length,
                        usage: BufferUsages::MAP_WRITE | BufferUsages::COPY_SRC,
                        mapped_at_creation: true,
                    }),
                    state: Arc::new(AtomicU8::new(MAPPED)),
                });
                self.staging.last().unwrap()
            }
        };
        slot.state.store(IN_FLIGHT, Ordering::Release);
        let input = &slot.buffer;
        {
            let mut mapped = input.slice(..length).get_mapped_range_mut();
            for ((layer, frame), dest) in batch.iter().zip(mapped.chunks_exact_mut(stride)) {
                dest[..4].copy_from_slice(&layer.to_le_bytes());
                dest[4..4 + frame.bytes.len()].copy_from_slice(&frame.bytes);
            }
        }
        input.unmap();
        // Reuse both buffers in command order. Queue writes would overwrite
        // preceding batches with the last one's bytes before submission.
        for (slot, len) in [
            (&mut self.input, length),
            (&mut self.scratch, (scratch * batch.len()) as u64),
        ] {
            if slot.size() < len {
                *slot = buffer(device, len);
                for array in &mut self.arrays {
                    array.plans.clear();
                }
            }
        }
        encoder.copy_buffer_to_buffer(input, 0, &self.input, 0, length);
        let state = slot.state.clone();
        encoder.map_buffer_on_submit(input, MapMode::Write, .., move |result| {
            state.store(
                if result.is_ok() { MAPPED } else { FAILED },
                Ordering::Release,
            );
        });
        let key = plan_key(frame);
        let array = &self.arrays[index];
        if !array.plans.contains_key(&key) {
            let plan = self.prepare(device, frame, &array.texture);
            self.arrays[index].plans.insert(key, plan);
        }
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor::default());
        for (group, groups, vertical) in &self.arrays[index].plans[&key] {
            pass.set_pipeline(if *vertical {
                &self.vertical
            } else {
                &self.horizontal
            });
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(groups.x, groups.y, batch.len() as u32);
        }
    }

    fn prepare(&self, device: &Device, frame: &Frame, target: &Texture) -> Plan {
        let mut steps = Vec::new();
        let mut src = frame.source;
        let mut dst = frame.size;
        let mut planes = frame.planes;
        for level in 0..target.mip_level_count() {
            let scaled = src != dst;
            let params = Params {
                src: src.to_array(),
                dst: dst.to_array(),
                planes,
                stride_words: (frame.upload_bytes() / 4) as u32,
                _pad: 0,
            };
            let uniform = device.create_buffer_init(&BufferInitDescriptor {
                label: Some("video geometry"),
                contents: bytemuck::bytes_of(&params),
                usage: BufferUsages::UNIFORM,
            });
            let previous = level.checked_sub(1).map(|mip| previous_mip(target, mip));
            let output = target.create_view(&TextureViewDescriptor {
                dimension: Some(TextureViewDimension::D2Array),
                base_mip_level: level,
                mip_level_count: Some(1),
                usage: Some(TextureUsages::STORAGE_BINDING),
                ..Default::default()
            });
            let entries = [
                BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: self.input.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: self.scratch.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::TextureView(
                        previous.as_ref().unwrap_or(&self.empty),
                    ),
                },
                BindGroupEntry {
                    binding: 4,
                    resource: BindingResource::TextureView(&output),
                },
            ];
            let mut dispatch = |pipeline: &ComputePipeline, height: u32, vertical: bool| {
                let group = device.create_bind_group(&BindGroupDescriptor {
                    label: Some("video"),
                    layout: &pipeline.get_bind_group_layout(0),
                    entries: &entries,
                });
                let groups = UVec2::new(dst.x.div_ceil(8), height.div_ceil(8));
                steps.push((group, groups, vertical));
            };
            dispatch(
                &self.horizontal,
                if level == 0 { src.y } else { dst.y },
                false,
            );
            if level == 0 && scaled {
                dispatch(&self.vertical, dst.y, true);
            }
            src = dst;
            dst = (dst / 2).max(UVec2::ONE);
            planes.depth = 1; // Subsequent levels read the previous mip.
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_video_adapters_never_need_a_storage_or_srgb_reinterpretation_view() {
        let flags = DownlevelFlags::all();
        let storage = TextureUsages::STORAGE_BINDING;
        let mut limits = Limits::default();
        assert_eq!(
            storage_limit(flags, storage, &limits),
            Some(limits.max_storage_buffer_binding_size as usize)
        );
        for missing in [
            DownlevelFlags::VIEW_FORMATS,
            DownlevelFlags::COMPUTE_SHADERS,
        ] {
            assert!(storage_limit(flags - missing, storage, &limits).is_none());
        }
        assert!(storage_limit(flags, TextureUsages::TEXTURE_BINDING, &limits).is_none());
        limits.max_storage_textures_per_shader_stage = 0;
        assert!(storage_limit(flags, storage, &limits).is_none());
    }

    #[test]
    fn video_shader_validates_and_has_matching_uniform_layout() {
        let module = naga::front::wgsl::parse_str(include_str!("video.wgsl")).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        let (_, params) = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some("Params"))
            .unwrap();
        let naga::TypeInner::Struct { span, .. } = params.inner else {
            panic!("Params must be a struct")
        };
        assert_eq!(span as usize, std::mem::size_of::<Params>());
    }

    fn headless_device() -> Option<(Device, Queue)> {
        use futures_lite::future::block_on;
        let instance = Instance::new(&InstanceDescriptor {
            backends: crate::preferred_render_backends(),
            ..Default::default()
        });
        let adapter = block_on(instance.request_adapter(&Default::default()))
            .map_err(|e| eprintln!("Skipping video GPU test without an adapter: {e}"))
            .ok()?;
        storage_limit(
            adapter.get_downlevel_capabilities().flags,
            adapter
                .get_texture_format_features(TextureFormat::Rgba8Unorm)
                .allowed_usages,
            &adapter.limits(),
        )
        .or_else(|| {
            eprintln!("Skipping video GPU test on an adapter without video compute support");
            None
        })?;
        Some(block_on(adapter.request_device(&Default::default())).unwrap())
    }

    #[test]
    fn odd_video_mip_matches_ffmpeg_and_the_shared_linear_resampler() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let Some((device, queue)) = headless_device() else {
            return;
        };
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let mut converter = Converter::new(&device);
        let size = UVec2::new(17, 9);
        let handle = bevy::prelude::Assets::<Image>::default().reserve_handle();
        let id = handle.id();
        converter.allocate(&device, &mut [(id, size)], |_, _, _| {});
        for fmt in [
            "yuv420p",
            "yuv420p10le",
            "yuv422p",
            "yuv422p10le",
            "yuv444p",
            "yuv444p10le",
            "nv12",
            "p010le",
            "p012le",
            "yuv420p12le",
            "yuv422p12le",
        ] {
            let mut planes = Planes::parse(fmt, "left").unwrap();
            assert!(planes.color("tv", "bt709"));
            let mut bytes = Vec::new();
            let luma = (0..17 * 9).map(|i| if i % 2 == 0 { 54u8 } else { 193 });
            let [sx, sy] = planes.subsample;
            let width = size.x.div_ceil(sx);
            let samples = width * size.y.div_ceil(sy);
            let u = (0..samples).map(|i| 110 + (i % width / 2) as u8);
            let v = (0..samples).map(|i| 145 - (i / width) as u8);
            let chroma: Vec<_> = if planes.interleaved == 1 {
                u.zip(v).flat_map(|(u, v)| [u, v]).collect()
            } else {
                u.chain(v).collect()
            };
            for code in luma.chain(chroma) {
                if planes.depth == 8 {
                    bytes.push(code);
                } else {
                    bytes.extend_from_slice(
                        &(((u16::from(code) << (planes.depth - 8)) + 1) << planes.shift)
                            .to_le_bytes(),
                    );
                }
            }
            let mut child = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-threads",
                    "1",
                    "-filter_threads",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    fmt,
                    "-s",
                    "17x9",
                    "-color_range",
                    "tv",
                    "-colorspace",
                    "bt709",
                    "-chroma_sample_location",
                    "left",
                    "-i",
                    "pipe:0",
                    "-frames:v",
                    "1",
                    "-threads:v",
                    "1",
                    "-sws_flags",
                    crate::video_frame::CHROMA_FILTER,
                    "-pix_fmt",
                    "rgba",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&bytes).unwrap();
            let rgba = child.wait_with_output().unwrap();
            assert!(rgba.status.success());
            let expected =
                spatial_api::resample::downsample_rgba8_linear_antiring(&rgba.stdout, 17, 9, 8, 4);
            let frame = Frame {
                displayed: size,
                source: size,
                size,
                planes,
                bytes,
                cpu_mips: false,
            };
            let mut encoder = device.create_command_encoder(&Default::default());
            converter.encode(&device, &mut encoder, &HashMap::from([(id, &frame)]));
            let buffer = device.create_buffer(&BufferDescriptor {
                label: None,
                size: 4 * 256,
                usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                TexelCopyTextureInfo {
                    mip_level: 1,
                    ..converter.arrays[0].texture.as_image_copy()
                },
                TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: TexelCopyBufferLayout {
                        bytes_per_row: Some(256),
                        ..Default::default()
                    },
                },
                Extent3d {
                    width: 8,
                    height: 4,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([encoder.finish()]);
            buffer
                .slice(..)
                .map_async(MapMode::Read, |result| result.unwrap());
            device.poll(PollType::wait_indefinitely()).unwrap();
            let data = buffer.slice(..).get_mapped_range();
            let actual = data
                .as_chunks::<256>()
                .0
                .iter()
                .flat_map(|row| &row[..8 * 4]);
            let max = actual
                .zip(expected)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap();
            assert!(max <= 2, "{fmt}: maximum error {max}");
        }
    }

    #[test]
    fn alternating_video_sources_keep_one_batch_and_plan_per_layout() {
        let Some((device, queue)) = headless_device() else {
            return;
        };
        let mut converter = Converter::new(&device);
        let size = UVec2::new(17, 9);
        let images = bevy::prelude::Assets::<Image>::default();
        let handles = [(); 6].map(|_| images.reserve_handle());
        let ids = handles.each_ref().map(|h| h.id());
        converter.allocate(&device, &mut ids.map(|id| (id, size)), |_, _, _| {});
        let a = Frame::rgba(size, vec![255; 17 * 9 * 4]);
        let b = Frame {
            size,
            ..Frame::rgba(size * 2, vec![128; 34 * 18 * 4])
        };
        let frames = ids.into_iter().zip([&a, &b, &a, &b, &a, &b]).collect();
        let run = |converter: &mut Converter| {
            let mut encoder = device.create_command_encoder(&Default::default());
            converter.encode(&device, &mut encoder, &frames);
            queue.submit([encoder.finish()]);
            device.poll(PollType::wait_indefinitely()).unwrap();
            assert_eq!(converter.staging.len(), 2);
        };
        // A growth of the shared input or scratch buffer invalidates old bindings.
        run(&mut converter);
        run(&mut converter);
        let plans = &converter.arrays[0].plans;
        assert_eq!(plans.len(), 2);
        let first = plans[&plan_key(&a)][0].0.clone();
        run(&mut converter);
        assert_eq!(converter.arrays[0].plans[&plan_key(&a)][0].0, first);
    }

    #[test]
    fn video_plan_cache_keeps_one_plan_per_layer_across_sparse_updates() {
        let Some((device, queue)) = headless_device() else {
            return;
        };
        let mut converter = Converter::new(&device);
        let size = UVec2::new(17, 9);
        let images = bevy::prelude::Assets::<Image>::default();
        let handles = [(); 2].map(|_| images.reserve_handle());
        let [a, b] = handles.each_ref().map(|h| h.id());
        converter.allocate(&device, &mut [(a, size), (b, size)], |_, _, _| {});
        let frame = Frame::rgba(size, vec![255; 17 * 9 * 4]);
        let large = Frame {
            size,
            ..Frame::rgba(size * 2, vec![128; 34 * 18 * 4])
        };
        for frames in [
            HashMap::from([(b, &large)]),
            HashMap::from([(a, &frame)]),
            HashMap::from([(a, &frame)]),
        ] {
            let mut encoder = device.create_command_encoder(&Default::default());
            converter.encode(&device, &mut encoder, &frames);
            queue.submit([encoder.finish()]);
            device.poll(PollType::wait_indefinitely()).unwrap();
        }
        assert_eq!(converter.arrays[0].plans.len(), 2);
    }

    #[test]
    fn staggered_video_previews_share_dispatches_and_charge_spare_layers() {
        let Some((device, _queue)) = headless_device() else {
            return;
        };
        let mut converter = Converter::new(&device);
        let empty = converter.workspace_bytes();
        let size = UVec2::new(256, 144);
        let images = bevy::prelude::Assets::<Image>::default();
        let handles = [(); 60].map(|_| images.reserve_handle());
        for (index, handle) in handles.iter().enumerate() {
            converter.allocate(&device, &mut [(handle.id(), size)], |_, _, _| {});
            if index == 0 {
                assert_eq!(converter.workspace_bytes(), empty);
            }
        }
        assert_eq!(converter.arrays.len(), 4);
        let bytes = crate::media_decode::BillboardTextureFormat::Rgba8.surface_bytes(256, 144);
        assert_eq!(converter.workspace_bytes(), empty + 4 * bytes);
    }

    #[test]
    fn sparse_video_updates_preserve_paused_layers_and_reuse_vacancies() {
        let Some((device, queue)) = headless_device() else {
            return;
        };
        let mut converter = Converter::new(&device);
        let images = bevy::prelude::Assets::<Image>::default();
        let handles = [(); 4].map(|_| images.reserve_handle());
        let [a, b, c, d] = handles.each_ref().map(|h| h.id());
        let size = UVec2::new(17, 9);
        let mut slots = HashMap::new();
        converter.allocate(
            &device,
            &mut [(a, size), (b, size), (c, size)],
            |id, tex, layer| {
                slots.insert(id, (tex.clone(), layer));
            },
        );
        assert_eq!(converter.arrays.len(), 1);
        let frame = |pixel: [u8; 4]| Frame::rgba(size, pixel.repeat(17 * 9));
        let red = frame([255, 0, 0, 255]);
        let green = frame([0, 255, 0, 255]);
        let blue = frame([0, 0, 255, 255]);
        let mut encoder = device.create_command_encoder(&Default::default());
        converter.encode(
            &device,
            &mut encoder,
            &HashMap::from([(a, &red), (b, &green), (c, &blue)]),
        );
        converter.encode(
            &device,
            &mut encoder,
            &HashMap::from([(a, &blue), (c, &red)]),
        );
        let readback = device.create_buffer(&BufferDescriptor {
            label: None,
            size: 12,
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        for (i, id) in [a, b, c].into_iter().enumerate() {
            let (texture, layer) = &slots[&id];
            encoder.copy_texture_to_buffer(
                TexelCopyTextureInfo {
                    texture,
                    mip_level: texture.mip_level_count() - 1,
                    origin: Origin3d {
                        z: *layer,
                        ..Default::default()
                    },
                    aspect: TextureAspect::All,
                },
                TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: TexelCopyBufferLayout {
                        offset: (i * 4) as u64,
                        ..Default::default()
                    },
                },
                Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }
        queue.submit([encoder.finish()]);
        readback
            .slice(..)
            .map_async(MapMode::Read, |result| result.unwrap());
        device.poll(PollType::wait_indefinitely()).unwrap();
        assert_eq!(
            &*readback.slice(..).get_mapped_range(),
            &[0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255]
        );

        let workspace = converter.workspace_bytes();
        assert_eq!(converter.staging.len(), 2);
        let mut next = device.create_command_encoder(&Default::default());
        converter.encode(
            &device,
            &mut next,
            &HashMap::from([(a, &red), (b, &green), (c, &blue)]),
        );
        assert_eq!(converter.staging.len(), 1);
        assert!(converter.workspace_bytes() < workspace);
        queue.submit([next.finish()]);
        let workspace = converter.workspace_bytes();
        converter.retain(|id| id != b);
        assert_eq!(
            converter.workspace_bytes(),
            workspace
                + crate::media_decode::BillboardTextureFormat::Rgba8.surface_bytes(size.x, size.y)
        );
        converter.allocate(&device, &mut [(d, size)], |id, _, layer| {
            assert_eq!((id, layer), (d, slots[&b].1));
        });
        assert_eq!(converter.workspace_bytes(), workspace);
        converter.retain(|_| false);
        assert!(converter.is_empty());
    }
}
