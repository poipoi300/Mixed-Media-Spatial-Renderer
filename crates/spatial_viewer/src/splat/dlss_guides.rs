//! The guide buffers DLSS Ray Reconstruction reads alongside colour, depth
//! and motion.
//!
//! What each guide holds, and why that is a statement about this scene rather
//! than an invented material, is documented in `shaders/dlss_guides.wgsl`. In
//! short: normals come from the merged depth -- exact for cube faces and for
//! viewport-parallel billboards, approximate for axis-locked ones -- and the
//! albedos declare every surface a white diffuse one, so RR treats the whole
//! image as radiance.
//!
//! Built from the depth NGX is handed anyway, in one compute pass over the
//! rendered subrect -- so the guides cover meshes and splats alike without
//! either renderer writing a G-buffer.

use bevy::prelude::*;

/// Normals in xyz, roughness in w: the packed layout, which is the one
/// `bevy_anti_alias` uses. RR wants normals as FP16 or FP32 floats, not the
/// `[0, 1]`-encoded unorm of Bevy's normal prepass.
const NORMAL_ROUGHNESS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// RR reads the first three channels; sRGB formats are not supported.
const ALBEDO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// Matches `@workgroup_size(8, 8)` in the shader.
const WORKGROUP_SIDE: u32 = 8;

/// `GuideUniforms` in the shader. Field order is the ABI.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GuideUniforms {
    world_from_clip: [f32; 16],
    camera_position: [f32; 4],
    render_size: [u32; 2],
    padding: [u32; 2],
}

/// The camera the depth was rendered from.
pub struct GuideCamera {
    /// Inverse of the jittered clip-from-world.
    pub world_from_clip: Mat4,
    pub position: Vec3,
}

/// The guides, as RR's render parameters take them.
pub struct GuideViews<'a> {
    pub normal_roughness: &'a wgpu::TextureView,
    pub diffuse_albedo: &'a wgpu::TextureView,
    pub specular_albedo: &'a wgpu::TextureView,
}

/// The compute pass that writes the guides, and the textures it writes.
pub struct GuidePass {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
    /// Rebuilt only when the render resolution changes.
    textures: Option<GuideTextures>,
}

struct GuideTextures {
    size: UVec2,
    normal_roughness: wgpu::TextureView,
    diffuse_albedo: wgpu::TextureView,
    specular_albedo: wgpu::TextureView,
}

impl GuidePass {
    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("dlss rr guides"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/dlss_guides.wgsl").into()),
        });
        let storage = |binding, format| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("dlss rr guides layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<GuideUniforms>() as u64,
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                storage(2, NORMAL_ROUGHNESS_FORMAT),
                storage(3, ALBEDO_FORMAT),
                storage(4, ALBEDO_FORMAT),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("dlss rr guides pipeline layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("dlss rr guides"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("build_guides"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dlss rr guides uniforms"),
            size: std::mem::size_of::<GuideUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            layout,
            uniforms,
            textures: None,
        }
    }

    /// Writes the guides for the rendered subrect of `depth`.
    ///
    /// `depth` may be larger than `render_size` -- the staged depth is copied
    /// at full size -- and only its top-left `render_size` is read, which is
    /// the same subrect NGX is told to read of every other input.
    pub fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        depth: &wgpu::TextureView,
        render_size: UVec2,
        camera: &GuideCamera,
    ) -> GuideViews<'_> {
        if self
            .textures
            .as_ref()
            .is_none_or(|textures| textures.size != render_size)
        {
            self.textures = Some(GuideTextures::new(device, render_size));
        }
        let textures = self
            .textures
            .as_ref()
            .expect("the guide textures were just created if they were missing");

        let uniforms = GuideUniforms {
            world_from_clip: camera.world_from_clip.to_cols_array(),
            camera_position: camera.position.extend(1.0).to_array(),
            render_size: render_size.to_array(),
            padding: [0; 2],
        };
        queue.write_buffer(&self.uniforms, 0, bytemuck::bytes_of(&uniforms));

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dlss rr guides bind group"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(depth),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&textures.normal_roughness),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&textures.diffuse_albedo),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&textures.specular_albedo),
                },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("dlss rr guides"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.dispatch_workgroups(
            render_size.x.div_ceil(WORKGROUP_SIDE),
            render_size.y.div_ceil(WORKGROUP_SIDE),
            1,
        );
        drop(pass);

        GuideViews {
            normal_roughness: &textures.normal_roughness,
            diffuse_albedo: &textures.diffuse_albedo,
            specular_albedo: &textures.specular_albedo,
        }
    }
}

impl GuideTextures {
    fn new(device: &wgpu::Device, size: UVec2) -> Self {
        let create = |label, format| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: size.x,
                        height: size.y,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    // Written here as storage, read by NGX as a resource.
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        Self {
            size,
            normal_roughness: create("dlss rr normal roughness", NORMAL_ROUGHNESS_FORMAT),
            diffuse_albedo: create("dlss rr diffuse albedo", ALBEDO_FORMAT),
            specular_albedo: create("dlss rr specular albedo", ALBEDO_FORMAT),
        }
    }
}
