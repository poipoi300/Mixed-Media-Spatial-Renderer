use super::*;
use std::time::{Duration, Instant};

fn noise(w: u32, h: u32, alpha: bool) -> Vec<u8> {
    let mut seed = 123456789u32;
    let mut pixels = vec![0; (w * h * 4) as usize];
    for pixel in pixels.chunks_exact_mut(4) {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        pixel.copy_from_slice(&seed.to_le_bytes());
        if !alpha {
            pixel[3] = 255;
        }
    }
    pixels
}

type Resize = fn(&[u8], u32, u32, u32, u32) -> Vec<u8>;

fn measure(
    src: &[u8],
    mut w: u32,
    mut h: u32,
    tile: bool,
    chain: bool,
    resize: Resize,
) -> (Duration, Vec<Vec<u8>>) {
    let mut levels = Vec::new();
    let start = Instant::now();
    loop {
        let (dw, dh) = if tile {
            (128, 96)
        } else {
            ((w / 2).max(1), (h / 2).max(1))
        };
        let input = levels.last().map_or(src, Vec::as_slice);
        levels.push(resize(input, w, h, dw, dh));
        (w, h) = (dw, dh);
        if !chain || (w, h) == (1, 1) {
            return (start.elapsed(), levels);
        }
    }
}

// cargo test --release -p spatial_api benchmark_resample -- --ignored --nocapture
#[test]
#[ignore = "timings for large images"]
fn benchmark_resample() {
    for (name, w, h) in [
        ("mips", 4096, 3072),
        ("tile", 4096, 3072),
        ("1080p", 1920, 1080),
        ("4k", 3840, 2160),
        ("alpha", 1920, 1080),
    ] {
        let src = noise(w, h, name == "alpha");
        let run = |resize| measure(&src, w, h, name == "tile", name == "mips", resize);
        let variants: [(&str, Resize); 2] = [
            ("reference", reference::downsample_rgba8_linear_antiring),
            ("single", downsample_rgba8_linear_antiring),
        ];
        let (_, expected) = run(variants[0].1);
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..=5 {
            for i in 0..variants.len() {
                let index = (i + round) % variants.len();
                let (elapsed, actual) = run(variants[index].1);
                assert!(
                    actual == expected,
                    "{name} output differs for {}",
                    variants[index].0
                );
                if round > 0 {
                    times[index].push(elapsed);
                }
            }
        }
        for ((variant, _), mut samples) in variants.into_iter().zip(times) {
            samples.sort();
            eprintln!("{name} {variant} {samples:.2?}");
        }
    }
}

#[test]
fn matches_original_lanczos() {
    for (w, h, dw, dh) in [
        (1, 1, 1, 1),
        (1, 37, 1, 9),
        (51, 1, 7, 1),
        (1, 5, 4, 3),
        (5, 3, 5, 2),
        (17, 19, 7, 19),
        (4097, 7, 1, 2),
        (3, 2049, 2, 1),
        (127, 97, 64, 49),
        (258, 130, 129, 65),
        (320, 192, 10, 6),
        (153, 50, 17, 12),
        (120, 8, 15, 4),
        (31, 29, 43, 55),
        (256, 128, 128, 64),
    ]
    .into_iter()
    .chain((1..=24).map(|n| (2 * n, 2 * n, n, n)))
    {
        let mut edges = noise(w, h, true);
        for (i, px) in edges.chunks_exact_mut(4).enumerate() {
            let x = i as u32 % w;
            let y = i as u32 / w;
            let value = if x < w / 2 { 0 } else { 255 };
            px.copy_from_slice(&[
                value,
                255 - value,
                value,
                [0, 1, 127, 254, 255][y as usize % 5],
            ]);
        }
        for src in [
            noise(w, h, true),
            noise(w, h, false),
            edges,
            vec![0; (w * h * 4) as usize],
        ] {
            let expected = reference::downsample_rgba8_linear_antiring(&src, w, h, dw, dh);
            let actual = downsample_rgba8_linear_antiring(&src, w, h, dw, dh);
            assert_eq!(actual, expected, "{w}x{h} -> {dw}x{dh}");
        }
    }
}

#[test]
fn encoder_matches_srgb_at_bucket_and_rounding_boundaries() {
    let encoder = SrgbEncoder::shared();
    for (i, &(_, threshold)) in encoder.buckets.iter().enumerate() {
        let start = (SrgbEncoder::FIRST + i as u32) << 16;
        for bits in [start, start + 0xffff, threshold.to_bits()] {
            for value in (bits - 2..=bits + 2)
                .map(f32::from_bits)
                .filter(|x| x.is_finite())
            {
                assert_eq!(
                    encoder.encode(value),
                    reference::linear_f32_to_srgb_u8(value),
                    "{value}"
                );
            }
        }
    }
}
