//! Does a DISTANT, CROWDED scene fizzle, and why?
//!
//! The other probes render one or two billboards filling the frame. That is
//! the wrong shape for the defect reported at middle distance: see-through
//! fizzle from about 30 units out. Every conclusion drawn about that distance
//! so far was extrapolated from a single-billboard measurement, and two fixes
//! built on those extrapolations did not help -- so this builds the case
//! directly instead.
//!
//! The scene mirrors the real catalog layout: billboards 4.68 units across at
//! 6.0-unit spacing, viewed from far enough that each covers a couple of
//! hundred pixels, with the LOD prefix applied exactly as
//! `lod::prefix_for_screen_area` computes it.
//!
//! It renders the SAME camera repeatedly with only the frame counter
//! advancing, which is what a still camera does. A correct renderer converges:
//! every frame should resolve a pixel to the same billboard and nearly the
//! same colour. Fizzle is the opposite -- a pixel flipping between surfaces
//! frame to frame -- so the measurements are:
//!
//!   * how often a pixel's resolved billboard CHANGES between frames
//!   * the per-pixel temporal standard deviation of the resolved colour
//!
//! Each billboard gets a distinct flat colour, so which billboard won a pixel
//! is readable straight out of the image and needs no extra plumbing.
//!
//! Usage:
//!     scene_probe [frames] [distance] [passes]

use std::borrow::Cow;

const COMMON: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/common.wgsl");
const SPLAT: &str = include_str!("../../../../crates/spatial_viewer/src/splat/shaders/splat.wgsl");

const OUT_W: u32 = 512;
const OUT_H: u32 = 512;
const SS: u32 = 1;
/// A dispatch past this many workgroups in one dimension is rejected by the
/// API, so large passes spread over a 2D grid the shader flattens again --
/// exactly as the renderer does via `dispatch_grid_width`.
const MAX_WORKGROUPS_PER_DIMENSION: u32 = 65_535;

/// The catalog layout, from the benchmark report.
const BILLBOARD_SIDE: f32 = 4.68;
const SPACING: f32 = 6.0;
/// Gaussians per covered screen pixel -- `lod::GAUSSIANS_PER_PIXEL`.
const GAUSSIANS_PER_PIXEL: f32 = 3.0;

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
    gaussian_extent: u32,
    previous_view_projection: [[f32; 4]; 4],
    inverse_view_projection: [[f32; 4]; 4],
    history_blend: f32,
    fill_radius: i32,
    /// Sub-pixel camera jitter in output pixels. The probe holds the camera
    /// still and leaves this zero, so an unjittered position is the position.
    jitter_pixels: [f32; 2],
    unjittered_view_projection: [[f32; 4]; 4],
    previous_unjittered_view_projection: [[f32; 4]; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Instance {
    transform: [[f32; 4]; 4],
    gaussian_offset: u32,
    gaussian_count: u32,
    extent: [f32; 2],
}

const IDENTITY_MATRIX: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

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

/// One billboard, built from a REAL sidecar's geometry but recoloured.
///
/// The synthetic grid below is uniform: every gaussian the same size, opacity
/// exactly 1.0, evenly spaced. Real fitted gaussians are none of those things
/// -- opacity runs from 0.01 to 0.999, scales vary by orders of magnitude, and
/// they cluster where the image has detail. Those differences decide how often
/// a billboard lands NO sample in a pixel, which is exactly the quantity a
/// see-through artifact depends on.
///
/// Only the colour is replaced, so a pixel still names the billboard that won
/// it while the sampling statistics stay real.
fn gaussians_from_sidecar(path: &str, prefix: u32, color: [f32; 3]) -> (Vec<u8>, u32) {
    let bytes = std::fs::read(path).expect("read sidecar");
    let (header, records) = spatial_splat::decode(&bytes).expect("decode sidecar");
    let count = prefix.min(header.gaussian_count);
    let mut out = Vec::new();
    for record in records.iter().take(count as usize) {
        let g = spatial_splat::PackedGaussian::new(
            record.mean(),
            record.log_scale(),
            record.rotation.to_f32(),
            color,
            // PROBE_FORCE_OPACITY isolates which property of a real fit drives
            // the flipping: geometry (scales, positions, rotations) or opacity.
            // Setting it to 1 keeps the real geometry while making every
            // gaussian fully opaque, like the synthetic grid.
            std::env::var("PROBE_FORCE_OPACITY")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or_else(|| record.opacity.to_f32()),
        );
        out.extend_from_slice(bytemuck::bytes_of(&g));
    }
    (out, count)
}

/// One billboard: a dense grid of gaussians tiling the unit square in a flat
/// colour, so the resolved pixel names the billboard that won it.
fn make_gaussians(side: u32, color: [f32; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let spacing = 1.0 / side as f32;
    let sigma = spacing * 0.75;
    for y in 0..side {
        for x in 0..side {
            let g = spatial_splat::PackedGaussian::new(
                [(x as f32 + 0.5) * spacing, (y as f32 + 0.5) * spacing],
                [sigma.ln(), sigma.ln()],
                0.0,
                color,
                1.0,
            );
            bytes.extend_from_slice(bytemuck::bytes_of(&g));
        }
    }
    bytes
}

/// Distinct, well-separated colours so a pixel source is unambiguous even
/// after 8-bit quantisation.
fn palette(index: usize) -> [f32; 3] {
    const COLORS: [[f32; 3]; 6] = [
        [1.0, 0.2, 0.2],
        [0.2, 1.0, 0.2],
        [0.3, 0.4, 1.0],
        [1.0, 1.0, 0.2],
        [1.0, 0.3, 1.0],
        [0.2, 1.0, 1.0],
    ];
    COLORS[index % COLORS.len()]
}

fn main() {
    let mut args = std::env::args().skip(1);
    let frames: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(8);
    let distance: f32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(35.0);
    let pass_count: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(16);
    // A real `.splat` file, so the gaussian distribution is the FITTED one
    // rather than a uniform grid. Only the colour is replaced.
    let sidecar = args.next();

    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("adapter");
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: None,
        required_features: adapter.features(),
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .expect("device");
    device.on_uncaptured_error(std::sync::Arc::new(|e| panic!("wgpu error: {e}")));

    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("splat"),
        source: wgpu::ShaderSource::Wgsl(Cow::Owned(format!("{COMMON}\n{SPLAT}"))),
    });

    // Screen size of one billboard at this distance, and the LOD prefix that
    // follows from it -- the same arithmetic `update_splat_placements` runs.
    let fov = 45.0f32.to_radians();
    let half_tan = (fov * 0.5).tan();
    let screen_side = BILLBOARD_SIDE * OUT_H as f32 / (2.0 * distance * half_tan);
    // PROBE_LOD overrides gaussians-per-pixel, to test whether a longer prefix
    // suppresses the flipping or merely costs more.
    let per_pixel: f32 = std::env::var("PROBE_LOD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(GAUSSIANS_PER_PIXEL);
    let wanted = (screen_side * screen_side * per_pixel) as u32;

    // A grid deep enough that near billboards overlap far ones on screen,
    // which is the arrangement the defect needs.
    let (cols, rows, layers) = (5usize, 5usize, 6usize);
    let side = ((wanted as f32).sqrt().ceil() as u32).clamp(8, 256);
    let per_billboard = side * side;

    let mut gaussians = Vec::new();
    let mut instances: Vec<Instance> = Vec::new();
    for layer in 0..layers {
        for row in 0..rows {
            for col in 0..cols {
                let index = instances.len();
                let offset = (index as u32) * per_billboard;
                match sidecar.as_deref() {
                    Some(path) => {
                        let (mut bytes, _) =
                            gaussians_from_sidecar(path, per_billboard, palette(index));
                        // Every instance must span the same stride, or the
                        // offsets stop lining up with the buffer.
                        bytes.resize(
                            (per_billboard as usize)
                                * std::mem::size_of::<spatial_splat::PackedGaussian>(),
                            0,
                        );
                        gaussians.extend_from_slice(&bytes);
                    }
                    None => gaussians.extend_from_slice(&make_gaussians(side, palette(index))),
                }
                // Offset each layer by a THIRD of the spacing, so a nearer
                // billboard covers only part of the one behind it.
                //
                // Without the offset every layer sits at the same x, y and the
                // nearest simply occludes the rest outright -- no pixel is ever
                // contested, and the probe reports a clean frame while proving
                // nothing. Partial overlap is the whole point: it is where two
                // billboards compete for the same pixel across passes.
                let stagger = layer as f32 * SPACING / 3.0;
                let x = (col as f32 - (cols as f32 - 1.0) * 0.5) * SPACING + stagger;
                let y = (row as f32 - (rows as f32 - 1.0) * 0.5) * SPACING + stagger * 0.5;
                let z = -(layer as f32) * SPACING;
                instances.push(Instance {
                    transform: [
                        [1.0, 0.0, 0.0, 0.0],
                        [0.0, 1.0, 0.0, 0.0],
                        [0.0, 0.0, 1.0, 0.0],
                        [x, y, z, 1.0],
                    ],
                    gaussian_offset: offset,
                    gaussian_count: per_billboard,
                    extent: [BILLBOARD_SIDE, BILLBOARD_SIDE],
                });
            }
        }
    }
    gaussians.resize(gaussians.len().next_multiple_of(4), 0);
    let total_g = instances.len() as u32 * per_billboard;

    let source = match sidecar.as_deref() {
        Some(path) => path,
        None => "synthetic uniform grid",
    };
    println!(
        "{} billboards at {distance} units, {per_billboard} gaussians each ({total_g} total), {pass_count} passes [{source}]",
        instances.len(),
    );
    println!("billboard covers ~{screen_side:.0}x{screen_side:.0} px of a {OUT_W}x{OUT_H} frame");

    let near = 0.1f32;
    let far = 1000.0f32;
    let view = look_at([0.0, 0.0, distance], [0.0, 0.0, -10.0], [0.0, 1.0, 0.0]);
    let proj = perspective(fov, OUT_W as f32 / OUT_H as f32, near, far);
    let buffer_size = [OUT_W * SS, OUT_H * SS];
    let max_points = 48_000_000u32;
    let pixels = buffer_size[0] * buffer_size[1];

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
    let ub = mk(
        "u",
        std::mem::size_of::<Uniforms>() as u64,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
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
    let history_color_tex = tex(wgpu::TextureFormat::Rgba8Unorm);
    let history_depth_tex = tex(wgpu::TextureFormat::R32Float);
    let history_color_view = history_color_tex.create_view(&Default::default());
    let history_depth_view = history_depth_tex.create_view(&Default::default());
    // The resolve pass writes screen-space motion for the external upscaler.
    // The probe never reads it, but the binding has to exist or the resolve
    // pipeline fails to match the shader's declared globals.
    let motion_tex = tex(wgpu::TextureFormat::Rg32Float);
    let motion_view = motion_tex.create_view(&Default::default());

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
            sampled_entry(2),
            sampled_entry(3),
            texture_entry(4, wgpu::TextureFormat::Rg32Float),
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[&data_layout, &output_layout],
        push_constant_ranges: &[],
    });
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
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::TextureView(&motion_view),
            },
        ],
    });

    let padded_row = (OUT_W * 4).next_multiple_of(256);
    let rb = mk(
        "rb",
        u64::from(padded_row * OUT_H),
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );

    // One frame per iteration, with ONLY the frame counter advancing -- a
    // perfectly still camera. History stays off so each frame is an
    // independent draw: temporal accumulation would hide the very variance
    // this exists to measure.
    let mut captures: Vec<Vec<u8>> = Vec::new();
    for frame in 0..frames {
        let uniforms = Uniforms {
            view,
            view_projection: mul(proj, view),
            projection: proj,
            buffer_size,
            output_size: [OUT_W, OUT_H],
            near_plane: near,
            far_plane: far,
            frame: frame + 1,
            billboard_count: instances.len() as u32,
            supersampling_factor: SS,
            pass_count,
            max_points_per_gaussian: 1 << 16,
            max_points,
            dispatch_grid_width: 65535,
            unbiased_sampling: 0,
            point_density: 1.0,
            gaussian_extent: total_g,
            previous_view_projection: IDENTITY_MATRIX,
            inverse_view_projection: IDENTITY_MATRIX,
            history_blend: 0.0,
            fill_radius: std::env::var("PROBE_FILL_RADIUS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8),
            jitter_pixels: [0.0; 2],
            // No jitter in the probe, so the unjittered matrices are the
            // jittered ones. Motion resolves to zero, which is correct for a
            // camera that does not move.
            unjittered_view_projection: mul(proj, view),
            previous_unjittered_view_projection: IDENTITY_MATRIX,
        };
        queue.write_buffer(&ub, 0, bytemuck::bytes_of(&uniforms));

        let wg = |n: u32| n.div_ceil(256);
        let grid = |n: u32| {
            let groups = wg(n);
            if groups <= MAX_WORKGROUPS_PER_DIMENSION {
                (groups, 1)
            } else {
                (
                    MAX_WORKGROUPS_PER_DIMENSION,
                    groups.div_ceil(MAX_WORKGROUPS_PER_DIMENSION),
                )
            }
        };
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut p = enc.begin_compute_pass(&Default::default());
            p.set_bind_group(0, &bind0, &[]);
            p.set_bind_group(1, &bind1, &[]);
            p.set_pipeline(&pipelines[0]);
            let (gx, gy) = grid(pixels * pass_count);
            p.dispatch_workgroups(gx, gy, 1);
            p.set_pipeline(&pipelines[1]);
            let (gx, gy) = grid(total_g);
            p.dispatch_workgroups(gx, gy, 1);
            p.set_pipeline(&pipelines[2]);
            let (gx, gy) = grid(max_points);
            p.dispatch_workgroups(gx, gy, 1);
            p.set_pipeline(&pipelines[3]);
            p.dispatch_workgroups(OUT_W.div_ceil(8), OUT_H.div_ceil(8), 1);
        }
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
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(OUT_H),
                },
            },
            wgpu::Extent3d {
                width: OUT_W,
                height: OUT_H,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        rb.slice(..).map_async(wgpu::MapMode::Read, |r| {
            r.expect("map color");
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        captures.push(rb.slice(..).get_mapped_range().to_vec());
        rb.unmap();
    }

    // Which billboard won each pixel, by nearest palette colour. Reading the
    // source back out of the image is what makes "this pixel changed surface"
    // measurable without threading an extra buffer through every pass.
    let classify = |px: &[u8], x: u32, y: u32| -> Option<usize> {
        let i = (y * padded_row + x * 4) as usize;
        if px[i + 3] == 0 {
            return None;
        }
        let rgb = [
            f32::from(px[i]) / 255.0,
            f32::from(px[i + 1]) / 255.0,
            f32::from(px[i + 2]) / 255.0,
        ];
        (0..6)
            .map(|c| {
                let p = palette(c);
                let d: f32 = (0..3).map(|k| (rgb[k] - p[k]).powi(2)).sum();
                (c, d)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(c, _)| c)
    };

    let mut flips = 0u64;
    let mut compared = 0u64;
    let mut empty = 0u64;
    let mut deviation_total = 0.0f64;
    let mut deviation_pixels = 0u64;

    for y in 0..OUT_H {
        for x in 0..OUT_W {
            let classes: Vec<Option<usize>> =
                captures.iter().map(|px| classify(px, x, y)).collect();
            if classes.iter().all(Option::is_none) {
                empty += 1;
                continue;
            }
            for pair in classes.windows(2) {
                compared += 1;
                if pair[0] != pair[1] {
                    flips += 1;
                }
            }
            // Temporal standard deviation of luminance at this pixel.
            let luminances: Vec<f64> = captures
                .iter()
                .map(|px| {
                    let i = (y * padded_row + x * 4) as usize;
                    0.2126 * f64::from(px[i]) / 255.0
                        + 0.7152 * f64::from(px[i + 1]) / 255.0
                        + 0.0722 * f64::from(px[i + 2]) / 255.0
                })
                .collect();
            let mean = luminances.iter().sum::<f64>() / luminances.len() as f64;
            let variance = luminances.iter().map(|l| (l - mean).powi(2)).sum::<f64>()
                / luminances.len() as f64;
            deviation_total += variance.sqrt();
            deviation_pixels += 1;
        }
    }

    let total_px = f64::from(OUT_W * OUT_H);
    println!();
    println!(
        "empty pixels      : {empty} ({:.2}%)",
        100.0 * empty as f64 / total_px
    );
    println!(
        "surface flips     : {flips} of {compared} frame-to-frame comparisons ({:.2}%)",
        100.0 * flips as f64 / compared.max(1) as f64,
    );
    println!(
        "mean temporal s.d.: {:.4} luminance over {deviation_pixels} pixels",
        deviation_total / deviation_pixels.max(1) as f64,
    );
    println!();
    println!("A still camera should converge: a pixel that keeps changing which");
    println!("billboard it shows is the fizzle, and the flip rate names it.");

    if let Ok(path) = std::env::var("PROBE_DUMP") {
        let mut rgb = Vec::with_capacity((OUT_W * OUT_H * 3) as usize);
        let last = captures.last().expect("at least one frame");
        for y in 0..OUT_H {
            for x in 0..OUT_W {
                let i = (y * padded_row + x * 4) as usize;
                rgb.extend_from_slice(&last[i..i + 3]);
            }
        }
        let file = std::fs::File::create(&path).expect("create dump");
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), OUT_W, OUT_H);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .expect("header")
            .write_image_data(&rgb)
            .expect("data");
        println!("wrote {path}");
    }
}
