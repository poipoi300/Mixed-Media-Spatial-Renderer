//! End-to-end guards on the fit, run against the real GPU.
//!
//! These exist because every serious defect in this encoder so far reported a
//! plausible number rather than an error: a fixed-point loss that truncated to
//! zero claimed an infinite PSNR, and a splat window sized from the initial
//! grid spacing silently clipped every gaussian that grew, costing ~60 dB on
//! an image that should be trivial. A synthetic image with a known answer
//! catches both; a real photograph catches neither.

use spatial_splat_encode_lib::{FitSettings, FitTarget, Fitter};

/// Builds a target filled with one linear colour.
fn flat(width: u32, height: u32, color: [f32; 3]) -> FitTarget {
    FitTarget {
        width,
        height,
        pixels: (0..(width * height)).flat_map(|_| color).collect(),
        source_width: width,
        source_height: height,
    }
}

fn psnr_db(mse: f32) -> f32 {
    10.0 * (1.0 / mse.max(1.0e-12)).log10()
}

#[test]
fn a_flat_image_fits_almost_exactly() {
    let Ok(fitter) = Fitter::new() else {
        eprintln!("no GPU available; skipping");
        return;
    };

    let target = flat(256, 256, [0.216, 0.216, 0.216]);
    let (header, gaussians) = fitter
        .fit(
            &target,
            FitSettings {
                iterations: 400,
                ..Default::default()
            },
        )
        .expect("fit should succeed");

    // Every gaussian only has to agree on one colour, so anything short of
    // near-perfect means the reconstruction is being clipped or mismeasured.
    let psnr = psnr_db(header.fit_mse);
    assert!(
        psnr > 60.0,
        "a flat image fitted to only {psnr:.1} dB; the splat window is probably \
         clipping gaussian tails, or the error is being mismeasured"
    );
    assert!(!gaussians.is_empty());
}

#[test]
fn reported_error_is_finite_and_positive() {
    let Ok(fitter) = Fitter::new() else {
        eprintln!("no GPU available; skipping");
        return;
    };

    // A gradient is not exactly representable by a few gaussians, so the error
    // must be a real number rather than the zero a truncating accumulator
    // produces.
    let mut target = flat(128, 128, [0.0; 3]);
    for y in 0..128usize {
        for x in 0..128usize {
            let base = (y * 128 + x) * 3;
            let value = x as f32 / 127.0;
            target.pixels[base] = value;
            target.pixels[base + 1] = 1.0 - value;
            target.pixels[base + 2] = 0.5;
        }
    }

    let (header, _) = fitter
        .fit(
            &target,
            FitSettings {
                iterations: 200,
                ..Default::default()
            },
        )
        .expect("fit should succeed");

    assert!(
        header.fit_mse.is_finite() && header.fit_mse > 0.0,
        "error was {}; a zero here means the accumulator truncated rather than \
         measured",
        header.fit_mse
    );
    assert!(header.psnr_db().is_some());
}

#[test]
fn more_gaussians_improve_the_fit() {
    let Ok(fitter) = Fitter::new() else {
        eprintln!("no GPU available; skipping");
        return;
    };

    // Detail the fit cannot reach at low density but can at high, so the two
    // runs must not tie.
    let mut target = flat(192, 192, [0.0; 3]);
    for y in 0..192usize {
        for x in 0..192usize {
            let base = (y * 192 + x) * 3;
            let checker = if (x / 8 + y / 8) % 2 == 0 { 0.9 } else { 0.1 };
            target.pixels[base] = checker;
            target.pixels[base + 1] = checker;
            target.pixels[base + 2] = checker;
        }
    }

    let fit_at = |quality_fraction: f32| {
        fitter
            .fit(
                &target,
                FitSettings {
                    quality_fraction,
                    iterations: 300,
                    ..Default::default()
                },
            )
            .expect("fit should succeed")
            .0
            .fit_mse
    };

    let sparse = fit_at(0.02);
    let dense = fit_at(0.10);
    assert!(
        dense < sparse,
        "5x the gaussians did not improve the fit ({} vs {}); the optimizer is \
         probably not applying gradients",
        psnr_db(dense),
        psnr_db(sparse)
    );
}
