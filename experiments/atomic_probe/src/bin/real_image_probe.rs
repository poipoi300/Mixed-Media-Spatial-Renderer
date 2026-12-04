//! Does the GPU pipeline render a real `.splat` sidecar correctly?
//!
//! The synthetic probe proves the passes run and occlude. This proves the
//! thing that actually matters: a sidecar produced by the encoder, put through
//! the real shaders, comes out as the picture the encoder fitted.
//!
//! The comparison is against `experiments/render_vs_source.py`, which
//! implements the encoder's forward model independently in NumPy. The splat
//! pass is an unbiased sampler of that model, so the two should agree to within
//! stochastic noise. A large disagreement localizes the bug: to the shader if
//! the CPU model is right, to the encoder if both are wrong the same way.
//!
//! Usage:
//!     real_image_probe <path/to/image.png.splat> [out.png]

use std::borrow::Cow;

const COMMON: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/common.wgsl");
const SPLAT: &str = include_str!("../../../../crates/spatial_viewer/src/splat/shaders/splat.wgsl");

const SS: u32 = 2; // overridden by argv
const PASSES: u32 = 1;
const POINT_DENSITY: f32 = 4.0;
/// A dispatch past this many workgroups in one dimension is rejected by the
/// API, so large passes are spread over a 2D grid the shader flattens again.
const MAX_WORKGROUPS_PER_DIMENSION: u32 = 65_535;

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
    // Temporal accumulation. This probe renders one frame against a zeroed
    // history, so the matrices are unused and the blend is off; the fields
    // still have to be here, because this struct is an ABI against the shader's
    // uniform block and a short one shifts nothing -- it fails the size check.
    previous_view_projection: [[f32; 4]; 4],
    inverse_view_projection: [[f32; 4]; 4],
    history_blend: f32,
    /// Interior-hole fill search radius in output pixels; 0 disables it.
    fill_radius: i32,
    /// Sub-pixel jitter in output pixels. This probe holds the camera still
    /// and leaves it zero, so the unjittered matrices equal the jittered ones.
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

/// Orthographic clip-from-view, so the billboard maps exactly onto the output
/// grid and the comparison against the CPU render is pixel-for-pixel rather
/// than perspective-warped.
fn orthographic(half_w: f32, half_h: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
    [
        [1.0 / half_w, 0.0, 0.0, 0.0],
        [0.0, 1.0 / half_h, 0.0, 0.0],
        [0.0, 0.0, -2.0 / (far - near), 0.0],
        [0.0, 0.0, -(far + near) / (far - near), 1.0],
    ]
}

const IDENTITY_MATRIX: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn linear_to_srgb(value: f32) -> f32 {
    let v = value.clamp(0.0, 1.0);
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let splat_path = args
        .next()
        .expect("usage: real_image_probe <file.splat> [out.png]");
    let out_path = args.next().unwrap_or_else(|| "gpu_render.png".to_owned());
    let density: f32 = args
        .next()
        .and_then(|v| v.parse().ok())
        .unwrap_or(POINT_DENSITY);
    let passes: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(PASSES);
    // 1 = the paper's opacity-corrected sampler, 0 = plain sampling.
    let unbiased: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let ss: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(SS);

    let bytes = std::fs::read(&splat_path).expect("read sidecar");
    let (header, gaussians) = spatial_splat::decode(&bytes).expect("decode sidecar");
    println!(
        "{splat_path}: {} gaussians, source {}x{}",
        header.gaussian_count, header.source_width, header.source_height
    );
    if let Some(psnr) = header.psnr_db() {
        println!("encoder-reported PSNR: {psnr:.2} dB");
    }

    // Render at the fit resolution so the comparison is like-for-like.
    let source_long = header.source_width.max(header.source_height) as f32;
    // ZOOM reproduces standing close to a billboard: the same gaussians are
    // splatted across more screen pixels. That is the case the fit-resolution
    // render cannot show, and it is where the visible artifacts live.
    let zoom: f32 = std::env::var("PROBE_ZOOM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    let scale = (1024.0 / source_long).min(1.0) * zoom;
    let out_w = ((header.source_width as f32 * scale) as u32).max(1);
    let out_h = ((header.source_height as f32 * scale) as u32).max(1);
    println!("rendering at {out_w}x{out_h}");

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

    let mut records = bytemuck::cast_slice::<_, u8>(&gaussians).to_vec();
    records.resize(records.len().next_multiple_of(4), 0);

    // The quad is square; the image is not. Same convention as the renderer's
    // `billboard_extent`: the longer side fills the quad.
    let aspect_w = out_w as f32 / out_w.max(out_h) as f32;
    let aspect_h = out_h as f32 / out_w.max(out_h) as f32;
    let instances = vec![Instance {
        transform: [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ],
        gaussian_offset: 0,
        // LOD prefix, as `lod::prefix_for_screen_area` computes it: 3
        // gaussians per covered screen pixel. Without this the probe splats
        // the WHOLE file at every zoom, so it cannot reproduce a distant
        // billboard -- which is exactly where fizzle was reported.
        gaussian_count: std::env::var("PROBE_LOD")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .map(|per_pixel| {
                let budget = (out_w as f32) * (out_h as f32) * per_pixel;
                (budget as u32).clamp(64, header.gaussian_count)
            })
            .unwrap_or(header.gaussian_count),
        extent: [2.0 * aspect_w, 2.0 * aspect_h],
    }];

    let (near, far) = (0.1f32, 100.0f32);
    // Camera one unit back, looking down -Z at the quad at the origin.
    let view = [
        [1.0f32, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, -1.0, 1.0],
    ];
    let proj = orthographic(aspect_w, aspect_h, near, far);
    let mut view_projection = [[0.0f32; 4]; 4];
    for c in 0..4 {
        for r in 0..4 {
            view_projection[c][r] = (0..4).map(|k| proj[k][r] * view[c][k]).sum();
        }
    }

    let buffer_size = [out_w * ss, out_h * ss];
    let pixels = buffer_size[0] * buffer_size[1];
    let max_points = 64_000_000u32;

    let uniforms = Uniforms {
        view,
        view_projection,
        projection: proj,
        buffer_size,
        output_size: [out_w, out_h],
        near_plane: near,
        far_plane: far,
        frame: 1,
        billboard_count: 1,
        supersampling_factor: ss,
        pass_count: passes,
        max_points_per_gaussian: 1 << 16,
        max_points,
        dispatch_grid_width: MAX_WORKGROUPS_PER_DIMENSION,
        unbiased_sampling: unbiased,
        point_density: density,
        gaussian_extent: header.gaussian_count,
        // Identity is never read: history_blend 0 skips the reprojection.
        previous_view_projection: IDENTITY_MATRIX,
        inverse_view_projection: IDENTITY_MATRIX,
        history_blend: 0.0,
        fill_radius: std::env::var("PROBE_FILL_RADIUS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8),
        jitter_pixels: [0.0; 2],
        unjittered_view_projection: view_projection,
        previous_unjittered_view_projection: IDENTITY_MATRIX,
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

    let ub = mk(
        "u",
        std::mem::size_of::<Uniforms>() as u64,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    );
    queue.write_buffer(&ub, 0, bytemuck::bytes_of(&uniforms));
    let gb = mk("g", records.len() as u64, storage);
    queue.write_buffer(&gb, 0, &records);
    let ib = mk("i", std::mem::size_of::<Instance>() as u64, storage);
    queue.write_buffer(&ib, 0, bytemuck::cast_slice(&instances));
    let count = header.gaussian_count;
    let wl = mk("wl", u64::from(max_points) * 4, storage);
    let ct = mk("ct", 16, storage);
    let img = mk("img", u64::from(pixels) * u64::from(passes) * 8, storage);

    let tex = |format| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: out_w,
                height: out_h,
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
    // Separate, never-written textures stand in for the history pair. Left at
    // their zeroed initial state, so alpha is 0 everywhere and the resolve
    // pass's reprojection rejects every sample -- this probe therefore measures
    // the single-frame estimate, with temporal accumulation contributing
    // nothing.
    let history_color_tex = tex(wgpu::TextureFormat::Rgba8Unorm);
    let history_depth_tex = tex(wgpu::TextureFormat::R32Float);
    let history_color_view = history_color_tex.create_view(&Default::default());
    let history_depth_view = history_depth_tex.create_view(&Default::default());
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
    // The resolve pass samples a history pair for temporal accumulation. This
    // probe renders ONE frame, so it binds the write textures themselves as
    // history: their contents are the cleared initial state (alpha 0), which
    // the reprojection correctly rejects, so the measured image is the
    // un-accumulated single-frame estimate -- exactly what this probe is for.
    let history_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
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
            history_entry(2),
            history_entry(3),
            // Motion vectors for the external upscaler. Unread here, but the
            // binding must exist or the resolve pipeline fails to match.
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
        let (gx, gy) = grid(pixels * passes);
        p.dispatch_workgroups(gx, gy, 1);
        p.set_pipeline(&pipelines[1]);
        let (gx, gy) = grid(count);
        p.dispatch_workgroups(gx, gy, 1);
        p.set_pipeline(&pipelines[2]);
        let (gx, gy) = grid(max_points);
        p.dispatch_workgroups(gx, gy, 1);
        p.set_pipeline(&pipelines[3]);
        p.dispatch_workgroups(out_w.div_ceil(8), out_h.div_ceil(8), 1);
    }

    // Texture-to-buffer copies need a 256-byte-aligned row stride.
    let padded_row = (out_w * 4).next_multiple_of(256);
    let rb = mk(
        "rb",
        u64::from(padded_row) * u64::from(out_h),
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
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(out_h),
            },
        },
        wgpu::Extent3d {
            width: out_w,
            height: out_h,
            depth_or_array_layers: 1,
        },
    );
    enc.copy_buffer_to_buffer(&ct, 0, &cb, 0, 16);
    let started = std::time::Instant::now();
    queue.submit([enc.finish()]);
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let gpu_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!("gpu time          : {gpu_ms:.1} ms");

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
    println!("density {density} passes {passes} unbiased {unbiased} ss {ss}");
    println!("points splatted   : {}", counters[0]);
    println!("visible gaussians : {} of {count}", counters[1]);

    let raw = rb.slice(..).get_mapped_range().to_vec();
    let mut rgb = Vec::with_capacity((out_w * out_h * 3) as usize);
    let mut alpha_hist = [0u32; 17];
    let mut covered = 0u64;
    for y in 0..out_h {
        let row = (y * padded_row) as usize;
        for x in 0..out_w {
            let i = row + (x * 4) as usize;
            if raw[i + 3] > 0 {
                covered += 1;
            }
            // Alpha is coverage = hits/slots. Anything below 255 means the
            // pixel is blended with whatever is behind it.
            alpha_hist[(raw[i + 3] as usize * 16) / 255] += 1;
            // The shader writes linear colour into an Rgba8Unorm storage
            // texture, which performs no encoding, so the sRGB transfer is
            // applied here for a viewable file.
            for channel in 0..3 {
                rgb.push((linear_to_srgb(raw[i + channel] as f32 / 255.0) * 255.0) as u8);
            }
        }
    }
    // Dump the coverage mask so hole GEOMETRY can be analysed offline --
    // cluster sizes, and how far a hole sits from the nearest covered pixel.
    // That distance is what sets the fill kernel radius, and it cannot be read
    // off a hole COUNT: the same 0.5% can be scattered singles or a few fat
    // blobs, and only the second needs a wide kernel.
    if let Ok(mask_path) = std::env::var("PROBE_MASK") {
        let mut mask = Vec::with_capacity((out_w * out_h) as usize);
        for y in 0..out_h {
            for x in 0..out_w {
                let i = (y * padded_row + x * 4) as usize;
                mask.push(u8::from(raw[i + 3] > 0) * 255);
            }
        }
        let file = std::fs::File::create(&mask_path).expect("create mask");
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), out_w, out_h);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .expect("mask header")
            .write_image_data(&mask)
            .expect("mask data");
        println!("wrote coverage mask {mask_path}");
    }

    println!(
        "covered pixels    : {covered} / {} ({:.1}%)",
        out_w * out_h,
        covered as f64 / f64::from(out_w * out_h) * 100.0
    );

    // Where are the holes, and are they dark?
    //
    // The user reported transparency appearing "mostly in black or almost
    // black regions". A hole needs every one of the ss^2 * passes sample slots
    // to be empty, so the question is whether dark content is systematically
    // undersampled -- which it would be if the loss were colour-dependent
    // rather than geometric. Measured against the NEIGHBOURHOOD luminance,
    // because the hole pixel itself carries no colour.
    {
        let luminance_at = |x: u32, y: u32| -> Option<f64> {
            let i = (y * padded_row + x * 4) as usize;
            (raw[i + 3] > 0).then(|| {
                0.2126 * f64::from(raw[i]) / 255.0
                    + 0.7152 * f64::from(raw[i + 1]) / 255.0
                    + 0.0722 * f64::from(raw[i + 2]) / 255.0
            })
        };
        let mut hole_neighbourhood = Vec::new();
        let mut all_luminance = Vec::new();
        for y in 0..out_h {
            for x in 0..out_w {
                let i = (y * padded_row + x * 4) as usize;
                if let Some(l) = luminance_at(x, y) {
                    all_luminance.push(l);
                    continue;
                }
                let _ = i;
                // A hole: average whatever covered pixels surround it.
                let mut total = 0.0;
                let mut seen = 0u32;
                for dy in -3i32..=3 {
                    for dx in -3i32..=3 {
                        let nx = x as i32 + dx;
                        let ny = y as i32 + dy;
                        if nx < 0 || ny < 0 || nx >= out_w as i32 || ny >= out_h as i32 {
                            continue;
                        }
                        if let Some(l) = luminance_at(nx as u32, ny as u32) {
                            total += l;
                            seen += 1;
                        }
                    }
                }
                if seen > 0 {
                    hole_neighbourhood.push(total / f64::from(seen));
                }
            }
        }
        if hole_neighbourhood.is_empty() {
            println!("holes             : none");
        } else {
            let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            println!(
                "holes             : {}, mean surrounding luminance {:.4} vs {:.4} overall",
                hole_neighbourhood.len(),
                mean(&hole_neighbourhood),
                mean(&all_luminance),
            );
            let dark = hole_neighbourhood.iter().filter(|l| **l < 0.05).count();
            println!(
                "                    {:.1}% of holes sit in near-black surroundings",
                100.0 * dark as f64 / hole_neighbourhood.len() as f64,
            );

            // INTERIOR holes are the ones that matter for compositing: a hole
            // surrounded by covered pixels is a sampling artifact inside an
            // opaque photograph, and whatever shows through it is wrong. A
            // hole at the billboard's EDGE is a real boundary, where seeing
            // past the image is correct.
            let mut interior = 0u32;
            let mut edge = 0u32;
            for y in 0..out_h {
                for x in 0..out_w {
                    if luminance_at(x, y).is_some() {
                        continue;
                    }
                    let mut covered_neighbours = 0u32;
                    for (dx, dy) in [
                        (-1i32, -1i32),
                        (0, -1),
                        (1, -1),
                        (-1, 0),
                        (1, 0),
                        (-1, 1),
                        (0, 1),
                        (1, 1),
                    ] {
                        let nx = x as i32 + dx;
                        let ny = y as i32 + dy;
                        if nx < 0 || ny < 0 || nx >= out_w as i32 || ny >= out_h as i32 {
                            continue;
                        }
                        if luminance_at(nx as u32, ny as u32).is_some() {
                            covered_neighbours += 1;
                        }
                    }
                    if covered_neighbours >= 5 {
                        interior += 1;
                    } else {
                        edge += 1;
                    }
                }
            }
            println!(
                "                    {interior} interior ({:.1}%), {edge} at an edge",
                100.0 * f64::from(interior) / f64::from(interior + edge),
            );
        }
    }

    let total_px = f64::from(out_w * out_h);
    println!("alpha distribution (0=transparent .. 16=opaque):");
    for (bucket, count) in alpha_hist.iter().enumerate() {
        if *count > 0 {
            println!(
                "  {bucket:2}/16: {:6.2}%",
                f64::from(*count) / total_px * 100.0
            );
        }
    }
    let fully_opaque = f64::from(alpha_hist[16]) / total_px * 100.0;
    println!("fully opaque      : {fully_opaque:.1}%  <- should be ~100% for a flat image");

    let file = std::fs::File::create(&out_path).expect("create output");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), out_w, out_h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .expect("png header")
        .write_image_data(&rgb)
        .expect("png data");
    println!("wrote {out_path}");
}
