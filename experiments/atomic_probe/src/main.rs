//! Does this adapter support the 64-bit atomicMin the splatting pass needs?
//!
//! The whole sort-free technique rests on packing depth in the high bits and
//! colour in the low bits of a u64, then letting a single atomicMin resolve
//! visibility. If the adapter cannot do that, the design has to change, so
//! this is checked against the real driver rather than assumed from a flag.

fn main() {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("no adapter");

    let info = adapter.get_info();
    println!(
        "adapter: {} ({:?}, {:?})",
        info.name, info.backend, info.device_type
    );

    let feats = adapter.features();
    let want_minmax = wgpu::Features::SHADER_INT64_ATOMIC_MIN_MAX;
    let want_all = wgpu::Features::SHADER_INT64_ATOMIC_ALL_OPS;
    let want_int64 = wgpu::Features::SHADER_INT64;
    println!(
        "SHADER_INT64                 : {}",
        feats.contains(want_int64)
    );
    println!(
        "SHADER_INT64_ATOMIC_MIN_MAX  : {}",
        feats.contains(want_minmax)
    );
    println!(
        "SHADER_INT64_ATOMIC_ALL_OPS  : {}",
        feats.contains(want_all)
    );

    if !feats.contains(want_minmax) || !feats.contains(want_int64) {
        println!("RESULT: unsupported -- 64-bit atomic min is NOT available here");
        return;
    }

    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: want_int64 | want_minmax,
        ..Default::default()
    }))
    .expect("device with int64 atomics");

    // Race 256 invocations to atomicMin one slot. Only the smallest survives,
    // which is exactly the depth-resolve the splatting pass relies on.
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("atomic64 probe"),
        source: wgpu::ShaderSource::Wgsl(
            r#"
@group(0) @binding(0) var<storage, read_write> slot: atomic<u64>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    // Distinct value per invocation; the minimum is a known constant.
    let depth = u64(1000u - gid.x);
    atomicMin(&slot, depth);
}
"#
            .into(),
        ),
    });

    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("slot"),
        size: 8,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_SRC
            | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&buf, 0, &u64::MAX.to_le_bytes());

    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: 8,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: buf.as_entire_binding(),
        }],
    });

    let mut enc = device.create_command_encoder(&Default::default());
    {
        let mut pass = enc.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(4, 1, 1);
    }
    enc.copy_buffer_to_buffer(&buf, 0, &readback, 0, 8);
    queue.submit([enc.finish()]);

    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let got = u64::from_le_bytes(slice.get_mapped_range()[..8].try_into().unwrap());

    // 256 invocations, gid 0..255, value = 1000 - gid -> min is 1000-255 = 745.
    let expected = 1000u64 - 255;
    println!("atomicMin result: {got} (expected {expected})");
    println!(
        "RESULT: {}",
        if got == expected {
            "SUPPORTED -- 64-bit atomic min works on this adapter"
        } else {
            "WRONG RESULT"
        }
    );
}
