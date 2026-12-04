//! Does the splat pipeline actually render a known scene correctly?
//!
//! Compiling proves syntax; this proves behaviour. It builds a tiny scene by
//! hand -- a flat-coloured billboard of uniform gaussians facing the camera,
//! plus a second billboard hidden behind it -- runs all five passes, reads the
//! resolved texture back, and checks colour, coverage and occlusion. Every bug
//! found in the encoder so far reported a plausible number rather than an
//! error, so the renderer gets the same treatment before it goes near the app.

use std::borrow::Cow;

const COMMON: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/common.wgsl");
const SPLAT: &str = include_str!("../../../../crates/spatial_viewer/src/splat/shaders/splat.wgsl");

const OUT_W: u32 = 64;
const OUT_H: u32 = 64;
const SS: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    view: [[f32; 4]; 4],
    view_projection: [[f32; 4]; 4],
    projection: [[f32; 4]; 4],
    buffer_size: [u32; 2],
    output_size: [u32; 2],
    near_plane: f32,
    far_plane: f32,
    frame: u32,
    billboard_count: u32,
    supersampling_factor: u32,
    pass_count: u32,
    max_points_per_gaussian: u32,
    max_points: u32,
    dispatch_grid_width: u32,
    unbiased_sampling: u32,
    point_density: f32,
    /// Highest gaussian slot the instances reach; bounds the preprocess tail.
    gaussian_extent: u32,
    previous_view_projection: [[f32; 4]; 4],
    inverse_view_projection: [[f32; 4]; 4],
    history_blend: f32,
    /// Interior-hole fill search radius in output pixels; 0 disables it.
    fill_radius: i32,
    _tail_padding: [u32; 2],
}

/// Never read: `history_blend` is 0, which skips the reprojection entirely.
const IDENTITY_MATRIX: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Instance {
    transform: [[f32; 4]; 4],
    gaussian_offset: u32,
    gaussian_count: u32,
    extent: [f32; 2],
}

/// Right-handed look-at, matching glam's convention.
fn look_at(eye: [f32; 3], center: [f32; 3], up: [f32; 3]) -> [[f32; 4]; 4] {
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let norm = |v: [f32; 3]| {
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        [v[0] / l, v[1] / l, v[2] / l]
    };
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let f = norm(sub(center, eye));
    let s = norm(cross(f, up));
    let u = cross(s, f);
    // Column-major, as WGSL mat4x4 expects.
    [
        [s[0], u[0], -f[0], 0.0],
        [s[1], u[1], -f[1], 0.0],
        [s[2], u[2], -f[2], 0.0],
        [-dot(s, eye), -dot(u, eye), dot(f, eye), 1.0],
    ]
}

fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    let t = 1.0 / (fov_y * 0.5).tan();
    [
        [t / aspect, 0.0, 0.0, 0.0],
        [0.0, t, 0.0, 0.0],
        [0.0, 0.0, (far + near) / (near - far), -1.0],
        [0.0, 0.0, (2.0 * far * near) / (near - far), 0.0],
    ]
}

fn mul(a: [[f32; 4]; 4], b: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0f32; 4]; 4];
    for c in 0..4 {
        for r in 0..4 {
            out[c][r] = (0..4).map(|k| a[k][r] * b[c][k]).sum();
        }
    }
    out
}

/// A grid of gaussians tiling the unit square, all one colour.
fn make_gaussians(side: u32, color: [f32; 3], opacity: f32) -> Vec<u8> {
    let mut bytes = Vec::new();
    let spacing = 1.0 / side as f32;
    // Slight overlap so the field has no gaps between neighbours.
    let sigma = spacing * 0.75;
    for y in 0..side {
        for x in 0..side {
            let g = spatial_splat::PackedGaussian::new(
                [(x as f32 + 0.5) * spacing, (y as f32 + 0.5) * spacing],
                [sigma.ln(), sigma.ln()],
                0.0,
                color,
                opacity,
            );
            bytes.extend_from_slice(bytemuck::bytes_of(&g));
        }
    }
    bytes
}

fn main() {
    // One pass, sweeping density: the cheap knob before paying for more passes.
    // Sweep passes as well as density. Only density was swept before, always
    // at ONE pass -- so the table that justified density 4.0 never tested the
    // renderer's actual `pass_count: 16`. Passes suppress the same leak for
    // free: an occluded pixel has to win EVERY pass to show through.
    for pass_count in [1u32, 4, 16] {
        for density in [1.0f32, 2.0, 4.0, 8.0] {
            run(pass_count, density);
        }
    }
}

fn run(pass_count: u32, density: f32) {
    let instance_desc = wgpu::Instance::default();
    let adapter = pollster::block_on(instance_desc.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("no adapter");
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: wgpu::Features::SHADER_INT64
            | wgpu::Features::SHADER_INT64_ATOMIC_MIN_MAX,
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .expect("device");
    device.on_uncaptured_error(std::sync::Arc::new(|e| panic!("wgpu error: {e}")));

    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("splat"),
        source: wgpu::ShaderSource::Wgsl(Cow::Owned(format!("{COMMON}\n{SPLAT}"))),
    });

    let side = 24u32;
    // Two billboards: a red one at the origin, a green one two units behind
    // it. Only the red may survive the depth resolve.
    let near_g = make_gaussians(side, [1.0, 0.0, 0.0], 1.0);
    let far_g = make_gaussians(side, [0.0, 1.0, 0.0], 1.0);
    let count = side * side;
    let mut gaussians = near_g.clone();
    gaussians.extend_from_slice(&far_g);
    gaussians.resize(gaussians.len().next_multiple_of(4), 0);

    let translate_z = |z: f32| {
        [
            [1.0f32, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, z, 1.0],
        ]
    };
    let instances = vec![
        Instance {
            transform: translate_z(0.0),
            gaussian_offset: 0,
            gaussian_count: count,
            extent: [2.0, 2.0],
        },
        Instance {
            transform: translate_z(-2.0),
            gaussian_offset: count,
            gaussian_count: count,
            extent: [2.0, 2.0],
        },
    ];

    let near = 0.1f32;
    let far = 100.0f32;
    let view = look_at([0.0, 0.0, 4.0], [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
    let fov = 45.0f32.to_radians();
    let proj = perspective(fov, OUT_W as f32 / OUT_H as f32, near, far);
    let buffer_size = [OUT_W * SS, OUT_H * SS];
    let max_points = 4_000_000u32;
    let total_g = count * 2;

    let uniforms = Uniforms {
        view,
        view_projection: mul(proj, view),
        projection: proj,
        buffer_size,
        output_size: [OUT_W, OUT_H],
        near_plane: near,
        far_plane: far,
        frame: 1,
        billboard_count: instances.len() as u32,
        supersampling_factor: SS,
        pass_count,
        max_points_per_gaussian: 1 << 16,
        max_points,
        dispatch_grid_width: 65535,
        unbiased_sampling: 0,
        point_density: density,
        gaussian_extent: total_g,
        previous_view_projection: IDENTITY_MATRIX,
        inverse_view_projection: IDENTITY_MATRIX,
        history_blend: 0.0,
        fill_radius: std::env::var("PROBE_FILL_RADIUS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8),
        _tail_padding: [0; 2],
    };

    let storage =
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;
    let mk = |label, size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let pixels = buffer_size[0] * buffer_size[1];

    let ub = mk(
        "u",
        std::mem::size_of::<Uniforms>() as u64,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    queue.write_buffer(&ub, 0, bytemuck::bytes_of(&uniforms));
    let gb = mk("g", gaussians.len() as u64, storage);
    queue.write_buffer(&gb, 0, &gaussians);
    let ib = mk(
        "i",
        (instances.len() * std::mem::size_of::<Instance>()) as u64,
        storage,
    );
    queue.write_buffer(&ib, 0, bytemuck::cast_slice(&instances));
    let wl = mk("wl", u64::from(max_points) * 4, storage);
    let ct = mk("ct", 16, storage);
    let img = mk(
        "img",
        u64::from(pixels) * u64::from(pass_count) * 8,
        storage,
    );

    let tex = |format| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: OUT_W,
                height: OUT_H,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    };
    let color_tex = tex(wgpu::TextureFormat::Rgba8Unorm);
    let depth_tex = tex(wgpu::TextureFormat::R32Float);
    let color_view = color_tex.create_view(&Default::default());
    let depth_view = depth_tex.create_view(&Default::default());
    // Stand-ins for the previous frame's pair. Never written, and never read
    // either: this probe runs with `history_blend` at 0 so the occlusion
    // result it measures is this frame's alone.
    let history_color_tex = tex(wgpu::TextureFormat::Rgba8Unorm);
    let history_depth_tex = tex(wgpu::TextureFormat::R32Float);
    let history_color_view = history_color_tex.create_view(&Default::default());
    let history_depth_view = history_depth_tex.create_view(&Default::default());

    let buffer_entry = |binding: u32, read_only: bool| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let data_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("data"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            buffer_entry(1, true),
            buffer_entry(2, true),
            buffer_entry(3, false),
            buffer_entry(4, false),
            buffer_entry(5, false),
        ],
    });
    let texture_entry = |binding: u32, format| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    };
    let sampled_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let output_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("output"),
        entries: &[
            texture_entry(0, wgpu::TextureFormat::Rgba8Unorm),
            texture_entry(1, wgpu::TextureFormat::R32Float),
            // The resolve pass samples the previous frame's pair. Never
            // written here -- `history_blend` is 0 -- but the bindings must
            // exist or the pipeline layout does not match the shader.
            sampled_entry(2),
            sampled_entry(3),
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[&data_layout, &output_layout],
        push_constant_ranges: &[],
    });

    // No `scan`: the prefix-sum pass was replaced by an atomic slot claim in
    // `preprocess`, so asking for that entry point now fails outright and this
    // probe could not run at all.
    let pipelines: Vec<_> = ["clear", "preprocess", "splat", "resolve"]
        .iter()
        .map(|e| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(e),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(e),
                compilation_options: Default::default(),
                cache: None,
            })
        })
        .collect();

    let bind0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &data_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: ub.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: gb.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: ib.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wl.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: ct.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: img.as_entire_binding(),
            },
        ],
    });
    let bind1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &output_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&color_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&depth_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&history_color_view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(&history_depth_view),
            },
        ],
    });

    let wg = |n: u32| n.div_ceil(256);
    let mut enc = device.create_command_encoder(&Default::default());
    {
        let mut p = enc.begin_compute_pass(&Default::default());
        p.set_bind_group(0, &bind0, &[]);
        p.set_bind_group(1, &bind1, &[]);
        // clear
        p.set_pipeline(&pipelines[0]);
        p.dispatch_workgroups(wg(pixels * pass_count), 1, 1);
        // preprocess -- also claims the work-list slots the old `scan` handed out
        p.set_pipeline(&pipelines[1]);
        p.dispatch_workgroups(wg(total_g), 1, 1);
        // splat
        p.set_pipeline(&pipelines[2]);
        p.dispatch_workgroups(wg(max_points), 1, 1);
        // resolve
        p.set_pipeline(&pipelines[3]);
        p.dispatch_workgroups(OUT_W.div_ceil(8), OUT_H.div_ceil(8), 1);
    }

    let rb = mk(
        "rb",
        (OUT_W * OUT_H * 4) as u64,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    let cb = mk(
        "cb",
        16,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &color_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &rb,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(OUT_W * 4),
                rows_per_image: Some(OUT_H),
            },
        },
        wgpu::Extent3d {
            width: OUT_W,
            height: OUT_H,
            depth_or_array_layers: 1,
        },
    );
    enc.copy_buffer_to_buffer(&ct, 0, &cb, 0, 16);
    queue.submit([enc.finish()]);

    rb.slice(..).map_async(wgpu::MapMode::Read, |r| {
        r.expect("map color");
    });
    cb.slice(..).map_async(wgpu::MapMode::Read, |r| {
        r.expect("map counters");
    });
    let _ = device.poll(wgpu::PollType::wait_indefinitely());

    let counters: Vec<u32> = cb
        .slice(..)
        .get_mapped_range()
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    println!("--- pass_count = {pass_count}, density = {density} ---");
    println!("points splatted   : {}", counters[0]);
    println!("visible gaussians : {} (of {total_g})", counters[1]);

    let px = rb.slice(..).get_mapped_range().to_vec();
    let at = |x: u32, y: u32| {
        let i = ((y * OUT_W + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };
    let center = at(OUT_W / 2, OUT_H / 2);
    println!("centre pixel RGBA : {center:?}");

    let mut covered = 0u32;
    let mut red = 0u32;
    let mut green = 0u32;
    for y in 0..OUT_H {
        for x in 0..OUT_W {
            let p = at(x, y);
            if p[3] > 0 {
                covered += 1;
            }
            if p[0] > 100 {
                red += 1;
            }
            if p[1] > 100 {
                green += 1;
            }
        }
    }
    println!("covered pixels    : {covered} / {}", OUT_W * OUT_H);
    println!("reddish / greenish: {red} / {green}");

    let ok_points = counters[0] > 0;
    let ok_visible = counters[1] == total_g;
    let ok_center_red = center[0] > 100 && center[1] < 60;
    let ok_occlusion = green == 0;
    let ok_coverage = covered > (OUT_W * OUT_H) / 3;
    println!();
    println!("points > 0            : {ok_points}");
    println!("all gaussians visible : {ok_visible}");
    println!("centre is red         : {ok_center_red}");
    println!("far billboard occluded: {ok_occlusion}");
    println!("coverage plausible    : {ok_coverage}");
    println!(
        "RESULT: {}",
        if ok_points && ok_visible && ok_center_red && ok_occlusion && ok_coverage {
            "RENDER OK"
        } else {
            "PROBLEM"
        }
    );
}
