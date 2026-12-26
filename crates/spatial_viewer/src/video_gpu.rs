//! One packed upload per displayed frame. All videos and mip levels share
//! the same horizontal work buffer, ordered by the render queue.
use crate::{
    media_decode::hero_mip_level_count,
    video_frame::{Frame, Planes},
};
use bevy::math::UVec2;
use bevy::prelude::{AssetId, Image};
use std::collections::HashMap;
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
}

pub fn texture(device: &Device, size: UVec2) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some("video"),
        size: Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: 1,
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

pub fn sampled(texture: &Texture, mip: Option<u32>) -> TextureView {
    texture.create_view(&TextureViewDescriptor {
        format: Some(SRGB),
        base_mip_level: mip.unwrap_or(0),
        mip_level_count: mip.map(|_| 1),
        usage: Some(TextureUsages::TEXTURE_BINDING),
        ..Default::default()
    })
}

pub struct Converter {
    horizontal: ComputePipeline,
    vertical: ComputePipeline,
    empty: TextureView,
    input: Buffer,
    scratch: Buffer,
    pub plans: HashMap<AssetId<Image>, Plan>,
}

pub struct Plan {
    source: UVec2,
    planes: Planes,
    steps: Vec<(BindGroup, UVec2, bool)>,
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
            empty: sampled(&texture(device, UVec2::ONE), None),
            input: buffer(device, 4),
            scratch: buffer(device, 16),
            plans: HashMap::new(),
        }
    }

    pub fn workspace_bytes(&self) -> usize {
        (self.input.size() + self.scratch.size()) as usize
    }

    pub fn encode(
        &mut self,
        device: &Device,
        encoder: &mut CommandEncoder,
        id: AssetId<Image>,
        frame: &Frame,
        target: &Texture,
    ) {
        let input = device.create_buffer_init(&BufferInitDescriptor {
            label: Some("video planes"),
            contents: &frame.bytes,
            usage: BufferUsages::COPY_SRC,
        });
        // Upload and reuse in command order. Queue writes here would overwrite
        // all preceding videos with the final one's bytes before submission.
        let rows = if frame.source == frame.size {
            (frame.size.x / 2).max(1)
        } else {
            frame.size.x
        };
        let scratch = u64::from(rows) * u64::from(frame.source.y) * 16;
        for (slot, len) in [
            (&mut self.input, input.size()),
            (&mut self.scratch, scratch),
        ] {
            if slot.size() < len {
                *slot = buffer(device, len);
                self.plans.clear();
            }
        }
        encoder.copy_buffer_to_buffer(&input, 0, &self.input, 0, input.size());
        if self
            .plans
            .get(&id)
            .is_none_or(|plan| plan.source != frame.source || plan.planes != frame.planes)
        {
            self.plans.insert(id, self.prepare(device, frame, target));
        }
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor::default());
        for (group, groups, vertical) in &self.plans[&id].steps {
            pass.set_pipeline(if *vertical {
                &self.vertical
            } else {
                &self.horizontal
            });
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(groups.x, groups.y, 1);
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
            };
            let uniform = device.create_buffer_init(&BufferInitDescriptor {
                label: Some("video geometry"),
                contents: bytemuck::bytes_of(&params),
                usage: BufferUsages::UNIFORM,
            });
            let previous = level.checked_sub(1).map(|mip| sampled(target, Some(mip)));
            let output = target.create_view(&TextureViewDescriptor {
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
            dispatch(&self.horizontal, src.y, false);
            if scaled {
                dispatch(&self.vertical, dst.y, true);
            }
            src = dst;
            dst = (dst / 2).max(UVec2::ONE);
            planes.bytes = 3;
        }
        Plan {
            source: frame.source,
            planes: frame.planes,
            steps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
