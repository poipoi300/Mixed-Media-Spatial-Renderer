use super::*;
use std::time::{Duration, Instant};

fn noise(w: u32, h: u32, alpha: bool) -> Vec<u8> {
    let mut seed = 123456789u32;
    let mut pixels = vec![0; (w * h * 4) as usize];
    for pixel in pixels.as_chunks_mut::<4>().0 {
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
    name: &str,
    resize: Resize,
) -> (Duration, Vec<Vec<u8>>) {
    let mut levels: Vec<Vec<u8>> = Vec::new();
    let chain = matches!(name, "mips" | "viewer");
    let start = Instant::now();
    loop {
        let (dw, dh) = if name == "tile" {
            (128, 96)
        } else {
            ((w / 2).max(1), (h / 2).max(1))
        };
        // For this large image the viewer sources every later mip from mip 1.
        let next = if name == "viewer" && !levels.is_empty() {
            resize(&levels[0], 2048, 1536, dw, dh)
        } else {
            resize(levels.last().map_or(src, Vec::as_slice), w, h, dw, dh)
        };
        levels.push(next);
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
        ("viewer", 4096, 3072),
        ("tile", 4096, 3072),
        ("1080p", 1920, 1080),
        ("4k", 3840, 2160),
        ("alpha", 1920, 1080),
    ] {
        let src = noise(w, h, name == "alpha");
        let run = |resize| measure(&src, w, h, name, resize);
        let variants: [(&str, Resize); 3] = [
            ("reference", reference::downsample_rgba8_linear_antiring),
            ("single", downsample_rgba8_linear_antiring),
            ("four", |src, w, h, dw, dh| {
                let mut out = vec![0; (dw * dh * 4) as usize];
                downsample_rgba8_linear_antiring_parallel_into(src, w, h, dw, dh, &mut out, 4);
                out
            }),
        ];
        let (_, expected) = run(variants[0].1);
        let mut times = [Vec::new(), Vec::new(), Vec::new()];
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
        for (i, px) in edges.as_chunks_mut::<4>().0.iter_mut().enumerate() {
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

#[test]
fn bands_match_the_whole_image_at_every_boundary() {
    for (w, h, dw, dh) in [
        (258, 266, 129, 133),
        (31, 303, 17, 73),
        (1, 2113, 1, 67),
        (19, 57, 19, 101),
        (31, 71, 31, 71),
    ] {
        let mut src = noise(w, h, true);
        for (y, row) in src.chunks_exact_mut(w as usize * 4).enumerate() {
            if y % 7 == 0 {
                row.fill(0);
            }
            if y % 7 == 1 {
                row.fill(255);
            }
        }
        let expected = reference::downsample_rgba8_linear_antiring(&src, w, h, dw, dh);
        for threads in [0, 1, 2, 3, 4, usize::MAX] {
            let mut out = vec![17; expected.len()];
            downsample_rgba8_linear_antiring_parallel_into(&src, w, h, dw, dh, &mut out, threads);
            assert_eq!(out, expected, "{threads} threads at {w}x{h} -> {dw}x{dh}");
        }
    }
}

#[test]
fn streaming_reads_once_in_order_and_stops_at_first_error() {
    for fail_at in [Some(0), Some(27), Some(65), None] {
        let mut next = 0;
        let result = try_downsample_rows_linear_antiring(64, 66, 32, 33, |y, row| {
            assert_eq!(y, next);
            next += 1;
            if Some(y) == fail_at {
                return Err(y);
            }
            row.fill([0.5, 0., 0., 0.5]);
            Ok(())
        });
        assert_eq!(next, fail_at.map_or(66, |y| y + 1));
        assert_eq!(result.err(), fail_at);
    }
}
