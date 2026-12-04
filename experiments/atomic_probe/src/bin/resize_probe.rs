//! Does the image buffer actually follow a window resize?
//!
//! The renderer sized this buffer once, at startup, and then indexed it with
//! the CURRENT window size forever after. Nothing failed when the window grew:
//! the passes index it arithmetically, so wgpu compiles the access as
//! `Restrict` or `Unchecked` and the pixels past the end are silently folded
//! onto the last element. The frame rendered partly correct and partly
//! constant, and ran FASTER for it.
//!
//! This reproduces the shape of that bug directly: write a distinct value to
//! every pixel index of a "large" frame through a buffer sized for a small
//! one, then check how many distinct values survive.
fn main() {
    let inst = wgpu::Instance::default();
    let adapter = pollster::block_on(inst.request_adapter(&Default::default())).expect("adapter");
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: wgpu::Features::SHADER_INT64
            | wgpu::Features::SHADER_INT64_ATOMIC_MIN_MAX,
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .expect("device");

    let shader = r#"
@group(0) @binding(0) var<storage, read_write> buf: array<u32>;
@group(0) @binding(1) var<uniform> total: u32;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= total) { return; }
    buf[gid.x] = gid.x + 1u;
}"#;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(shader.into()),
    });

    // A frame of 1000 pixels written through a buffer sized for 600.
    let frame_pixels = 1000u32;
    for (label, allocated) in [
        ("stale (sized for a smaller window)", 600u32),
        ("resized (sized for this window)", frame_pixels),
    ] {
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(allocated) * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let ub = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&ub, 0, &frame_pixels.to_le_bytes());
        let rb = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(allocated) * 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: ub.as_entire_binding(),
                },
            ],
        });
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut p = enc.begin_compute_pass(&Default::default());
            p.set_pipeline(&pipeline);
            p.set_bind_group(0, &bg, &[]);
            p.dispatch_workgroups(frame_pixels.div_ceil(64), 1, 1);
        }
        enc.copy_buffer_to_buffer(&buf, 0, &rb, 0, u64::from(allocated) * 4);
        queue.submit([enc.finish()]);
        rb.slice(..)
            .map_async(wgpu::MapMode::Read, |r| r.expect("map"));
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        let data: Vec<u32> = rb
            .slice(..)
            .get_mapped_range()
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        drop(rb.slice(..).get_mapped_range());

        let correct = data
            .iter()
            .enumerate()
            .filter(|(i, v)| **v == *i as u32 + 1)
            .count();
        println!("{label}: buffer holds {allocated} of {frame_pixels} frame pixels");
        println!(
            "   {correct}/{allocated} slots hold their own value  \
                  ({:.0}% of the frame rendered correctly)",
            100.0 * correct as f32 / frame_pixels as f32
        );
        rb.unmap();
    }
    println!("\nThe first case is the bug: the frame past the allocation is lost with no error.");
}
