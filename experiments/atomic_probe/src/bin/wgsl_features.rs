//! Do the exact u64/f16 constructs the splat passes rely on compile and run?
//!
//! The scalar `atomicMin` probe proved the feature exists. These are the
//! constructs the real passes are written in -- u64 built from u32 halves,
//! shifts, packing depth over colour, `atomicMin` into an *array* element,
//! and the hand-rolled f16 unpack -- each of which could fail independently
//! in naga even with the feature present. Checked before writing the passes
//! rather than discovered while debugging them.

fn main() {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("no adapter");

    let want = wgpu::Features::SHADER_INT64 | wgpu::Features::SHADER_INT64_ATOMIC_MIN_MAX;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: want,
        ..Default::default()
    }))
    .expect("device with int64 atomics");

    device.on_uncaptured_error(std::sync::Arc::new(|e| panic!("wgpu error: {e}")));

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("wgsl feature probe"),
        source: wgpu::ShaderSource::Wgsl(
            r#"
@group(0) @binding(0) var<storage, read_write> image: array<atomic<u64>>;
@group(0) @binding(1) var<storage, read_write> out: array<u32>;
// 18-byte f16 records, bound as u32 words exactly like the real gaussian buffer.
@group(0) @binding(2) var<storage, read> words: array<u32>;

const DEPTH_SHIFT: u32 = 36u;

fn empty_pixel() -> u64 {
    return (u64(0xFFFFFFFFu) << 32u) | u64(0xFFFFFFFFu);
}

fn pack(depth: u32, r: u32, g: u32, b: u32) -> u64 {
    return (u64(depth) << DEPTH_SHIFT) | (u64(r) << 24u) | (u64(g) << 12u) | u64(b);
}

fn unpack_f16(bits: u32) -> f32 {
    let sign = select(1.0, -1.0, (bits >> 15u) == 1u);
    let exponent = (bits >> 10u) & 0x1Fu;
    let mantissa = bits & 0x3FFu;
    if (exponent == 0u) {
        return sign * f32(mantissa) * 5.9604644775390625e-8;
    }
    if (exponent == 31u) {
        return select(sign * 65504.0, 0.0, mantissa != 0u);
    }
    let scale = exp2(f32(i32(exponent) - 15));
    return sign * scale * (1.0 + f32(mantissa) * 0.0009765625);
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    if (i == 0u) {
        // Depth in the high bits must dominate the compare: a nearer splat
        // with a huge colour still has to beat a farther one with none.
        atomicMin(&image[0], pack(500u, 4095u, 4095u, 4095u));
        atomicMin(&image[0], pack(900u, 0u, 0u, 0u));
    }
    if (i < 64u) {
        // Every lane races the same slot; only the nearest may survive.
        atomicMin(&image[1], pack(1000u - i, i & 0xFFFu, 0u, 0u));
    }

    workgroupBarrier();

    if (i == 0u) {
        // Round-trip the packed fields back out.
        let v = atomicLoad(&image[0]);
        out[0] = u32(v >> DEPTH_SHIFT);
        out[1] = u32((v >> 24u) & u64(0xFFFu));
        out[2] = u32((v >> 12u) & u64(0xFFFu));
        out[3] = u32(v & u64(0xFFFu));
        out[4] = u32(atomicLoad(&image[1]) >> DEPTH_SHIFT);
        // empty_pixel must have every depth bit set.
        out[5] = u32((empty_pixel() >> DEPTH_SHIFT) & u64(0xFFFFFFFu));

        // f16 unpack at both record phases: record 0 starts at a word
        // boundary, record 1 starts halfway into one (18 bytes = 4.5 words).
        out[6] = bitcast<u32>(unpack_f16(words[0] & 0xFFFFu));
        out[7] = bitcast<u32>(unpack_f16(words[0] >> 16u));
        out[8] = bitcast<u32>(unpack_f16(words[4] >> 16u));
    }
}
"#
            .into(),
        ),
    });

    // half::f16 values laid out as the real format does.
    let halves: Vec<u16> = (0..12)
        .map(|i| {
            half::f16::from_f32(match i {
                0 => 1.0,
                1 => -2.5,
                _ => i as f32,
            })
            .to_bits()
        })
        .collect();
    let mut word_bytes = Vec::new();
    for h in &halves {
        word_bytes.extend_from_slice(&h.to_le_bytes());
    }

    let image = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("image"),
        size: 16,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&image, 0, &[0xFFu8; 16]);

    let out = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("out"),
        size: 64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let words = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("words"),
        size: word_bytes.len() as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&words, 0, &word_bytes);
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: 64,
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
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: image.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: out.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: words.as_entire_binding(),
            },
        ],
    });

    let mut enc = device.create_command_encoder(&Default::default());
    {
        let mut p = enc.begin_compute_pass(&Default::default());
        p.set_pipeline(&pipeline);
        p.set_bind_group(0, &bind, &[]);
        p.dispatch_workgroups(1, 1, 1);
    }
    enc.copy_buffer_to_buffer(&out, 0, &readback, 0, 64);
    queue.submit([enc.finish()]);

    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let data = slice.get_mapped_range();
    let v: Vec<u32> = (0..16)
        .map(|i| u32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap()))
        .collect();

    let f = |w: u32| f32::from_bits(w);
    println!("depth (want 500, nearest wins over colour): {}", v[0]);
    println!(
        "colour r/g/b (want 4095/4095/4095):         {}/{}/{}",
        v[1], v[2], v[3]
    );
    println!("array race depth (want 937 = 1000-63):      {}", v[4]);
    println!("empty_pixel depth bits (want 268435455):    {}", v[5]);
    println!(
        "f16 word-aligned  (want 1.0, -2.5):         {}, {}",
        f(v[6]),
        f(v[7])
    );
    println!("f16 half-word     (want 9.0):               {}", f(v[8]));

    let ok = v[0] == 500
        && v[1] == 4095
        && v[2] == 4095
        && v[3] == 4095
        && v[4] == 937
        && v[5] == 268435455
        && f(v[6]) == 1.0
        && f(v[7]) == -2.5
        && f(v[8]) == 9.0;
    println!(
        "RESULT: {}",
        if ok {
            "ALL CONSTRUCTS OK"
        } else {
            "MISMATCH -- do not build on these"
        }
    );
}
