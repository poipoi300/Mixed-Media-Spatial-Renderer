//! `splat_encode` — fits catalog images to 2D gaussians and writes `.splat`
//! sidecars the viewer's splat renderer reads instead of decoding pixels.
//!
//! ```powershell
//! cargo run --release -p spatial_splat_encode -- --catalog /path/to/catalog
//! cargo run --release -p spatial_splat_encode -- --image one.png --quality 0.05
//! ```
//!
//! A full catalog takes hours, so the run is resumable: an image whose sidecar
//! already exists at the requested quality is skipped unless `--force` is set.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use spatial_splat_encode_lib::{FitSettings, FitTarget, Fitter};

/// Extensions worth fitting, matching the decoders the viewer links.
const IMAGE_SUFFIXES: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "jfif"];

struct Args {
    catalog: Option<PathBuf>,
    image: Option<PathBuf>,
    settings: FitSettings,
    force: bool,
    limit: Option<usize>,
}

fn main() -> Result<()> {
    let args = match parse_args()? {
        Some(args) => args,
        None => return Ok(()),
    };

    let images = collect_images(&args)?;
    anyhow::ensure!(!images.is_empty(), "no images found to encode");

    println!(
        "fitting {} image(s) at {:.1}% gaussians/texel, {} iterations",
        images.len(),
        args.settings.quality_fraction * 100.0,
        args.settings.iterations
    );

    let fitter = Fitter::new()?;
    let started = Instant::now();
    let (mut encoded, mut skipped, mut failed) = (0usize, 0usize, 0usize);

    for (index, path) in images.iter().enumerate() {
        let sidecar = sidecar_path(path);
        if !args.force && is_current(&sidecar, path, args.settings.quality_fraction) {
            skipped += 1;
            continue;
        }

        match encode_one(&fitter, path, &sidecar, args.settings) {
            Ok(report) => {
                encoded += 1;
                println!(
                    "[{}/{}] {} -> {} gaussians, {:.1} dB, {:.0} KiB ({:.2}x BC7), {:.1}s",
                    index + 1,
                    images.len(),
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    report.gaussians,
                    report.psnr_db,
                    report.bytes as f32 / 1024.0,
                    report.ratio_vs_bc7,
                    report.seconds,
                );
            }
            Err(error) => {
                failed += 1;
                // One unreadable file must not end a multi-hour batch.
                eprintln!(
                    "[{}/{}] {}: {error:#}",
                    index + 1,
                    images.len(),
                    path.display()
                );
            }
        }
    }

    println!(
        "done: {encoded} encoded, {skipped} already current, {failed} failed in {:.1}s",
        started.elapsed().as_secs_f32()
    );
    if failed > 0 {
        anyhow::bail!("{failed} image(s) failed to encode");
    }
    Ok(())
}

struct EncodeReport {
    gaussians: u32,
    psnr_db: f32,
    bytes: usize,
    ratio_vs_bc7: f32,
    seconds: f32,
}

fn encode_one(
    fitter: &Fitter,
    image_path: &Path,
    sidecar: &Path,
    settings: FitSettings,
) -> Result<EncodeReport> {
    let started = Instant::now();
    let decode_started = Instant::now();
    let target = load_target(image_path, settings.max_side)?;
    let decode_seconds = decode_started.elapsed().as_secs_f32();
    let fit_started = Instant::now();
    let (header, gaussians) = fitter.fit(&target, settings)?;
    if std::env::var_os("SPLAT_ENCODE_TRACE").is_some() {
        eprintln!(
            "  trace: decode {:.2}s, fit {:.2}s",
            decode_seconds,
            fit_started.elapsed().as_secs_f32()
        );
    }
    let bytes = spatial_splat::encode(&header, &gaussians);

    // Written via a temporary and renamed: a batch killed mid-write would
    // otherwise leave a partial sidecar that the next run counts as current.
    let temporary = sidecar.with_extension("splat.tmp");
    std::fs::write(&temporary, &bytes)
        .with_context(|| format!("writing {}", temporary.display()))?;
    std::fs::rename(&temporary, sidecar)
        .with_context(|| format!("renaming into {}", sidecar.display()))?;

    // BC7 costs one byte per texel of the square the viewer fits an image
    // into. Compared against the SOURCE square this ratio flatters the
    // encoding badly, because the fit runs on a downscaled copy: a 3797px
    // image fitted at 1024 would report 0.02x while actually describing 1/14
    // as much picture. The honest comparison is BC7 at the resolution the
    // gaussians actually represent.
    let square = target.width.max(target.height) as usize;
    let bc7_bytes = square * square;

    Ok(EncodeReport {
        gaussians: header.gaussian_count,
        psnr_db: header.psnr_db().unwrap_or(f32::INFINITY),
        bytes: bytes.len(),
        ratio_vs_bc7: bytes.len() as f32 / bc7_bytes.max(1) as f32,
        seconds: started.elapsed().as_secs_f32(),
    })
}

/// Loads and linearizes an image, downscaling to `max_side`.
fn load_target(path: &Path, max_side: u32) -> Result<FitTarget> {
    let decoded = image::open(path).with_context(|| format!("decoding {}", path.display()))?;
    let source_width = decoded.width();
    let source_height = decoded.height();

    let longest = source_width.max(source_height);
    let scaled = if max_side > 0 && longest > max_side {
        decoded.resize(max_side, max_side, image::imageops::FilterType::Lanczos3)
    } else {
        decoded
    };
    let rgb = scaled.to_rgb8();

    // sRGB -> linear before fitting. Averaging gaussians in sRGB would darken
    // every blend, and the renderer resolves into a linear target.
    let pixels = rgb
        .pixels()
        .flat_map(|pixel| {
            pixel
                .0
                .map(|channel| srgb_to_linear(channel as f32 / 255.0))
        })
        .collect();

    Ok(FitTarget {
        width: rgb.width(),
        height: rgb.height(),
        pixels,
        source_width,
        source_height,
    })
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn sidecar_path(image: &Path) -> PathBuf {
    let mut name = image.file_name().unwrap_or_default().to_os_string();
    // Appended, not substituted: `a.png` and `a.jpg` in one folder must not
    // collide on a single `a.splat`.
    name.push(".splat");
    image.with_file_name(name)
}

/// Whether a sidecar can be reused: present, parsable, fitted at the same
/// quality, and newer than the image it describes.
fn is_current(sidecar: &Path, image: &Path, quality_fraction: f32) -> bool {
    let Ok(bytes) = std::fs::read(sidecar) else {
        return false;
    };
    let Ok((header, _)) = spatial_splat::decode(&bytes) else {
        return false;
    };
    if (header.quality_fraction - quality_fraction).abs() > 1.0e-6 {
        return false;
    }
    let (Ok(sidecar_meta), Ok(image_meta)) = (sidecar.metadata(), image.metadata()) else {
        return false;
    };
    match (sidecar_meta.modified(), image_meta.modified()) {
        (Ok(sidecar_time), Ok(image_time)) => sidecar_time >= image_time,
        // No mtime available: re-fit rather than trust a stale sidecar.
        _ => false,
    }
}

fn collect_images(args: &Args) -> Result<Vec<PathBuf>> {
    let mut images = Vec::new();
    if let Some(image) = &args.image {
        images.push(image.clone());
    }
    if let Some(root) = &args.catalog {
        walk(root, &mut images)?;
        images.sort();
    }
    if let Some(limit) = args.limit {
        images.truncate(limit);
    }
    Ok(images)
}

fn walk(directory: &Path, images: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        std::fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?;
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, images)?;
        } else if is_image(&path) {
            images.push(path);
        }
    }
    Ok(())
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            let lowered = extension.to_ascii_lowercase();
            IMAGE_SUFFIXES.contains(&lowered.as_str())
        })
        .unwrap_or(false)
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        catalog: None,
        image: None,
        settings: FitSettings::default(),
        force: false,
        limit: None,
    };
    let mut raw = std::env::args().skip(1);

    while let Some(flag) = raw.next() {
        let mut value = || -> Result<String> {
            raw.next()
                .with_context(|| format!("{flag} expects a value"))
        };
        match flag.as_str() {
            "--catalog" => args.catalog = Some(PathBuf::from(value()?)),
            "--image" => args.image = Some(PathBuf::from(value()?)),
            "--quality" => args.settings.quality_fraction = value()?.parse()?,
            "--iterations" => args.settings.iterations = value()?.parse()?,
            "--learning-rate" => args.settings.learning_rate = value()?.parse()?,
            "--max-side" => args.settings.max_side = value()?.parse()?,
            "--limit" => args.limit = Some(value()?.parse()?),
            "--force" => args.force = true,
            "--help" | "-h" => {
                print_usage();
                return Ok(None);
            }
            other => anyhow::bail!("unknown flag {other}; try --help"),
        }
    }

    anyhow::ensure!(
        args.catalog.is_some() || args.image.is_some(),
        "pass --catalog <dir> or --image <file>; try --help"
    );
    anyhow::ensure!(
        args.settings.quality_fraction > 0.0 && args.settings.quality_fraction <= 1.0,
        "--quality must be in (0, 1]"
    );
    Ok(Some(args))
}

fn print_usage() {
    // Interpolated from `FitSettings::default()` rather than written out, so
    // the help can never document numbers the encoder does not use. It had
    // drifted once already -- advertising 0.02/400 while the code ran 0.04/600
    // -- which silently misleads anyone choosing a value from `--help`.
    let defaults = FitSettings::default();
    println!(
        "splat_encode - fit images to 2D gaussians for the splat renderer

  --catalog <dir>       encode every image under this directory, recursively
  --image <file>        encode a single image
  --quality <fraction>  gaussians per source texel [default: {quality}]
  --iterations <n>      gradient descent steps [default: {iterations}]
  --learning-rate <r>   Adam base learning rate [default: {learning_rate}]
  --max-side <px>       fit at most this long on the longest side [default: {max_side}]
  --limit <n>           stop after this many images
  --force               re-encode even when a current sidecar exists
  -h, --help            show this message",
        quality = defaults.quality_fraction,
        iterations = defaults.iterations,
        learning_rate = defaults.learning_rate,
        max_side = defaults.max_side,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_keeps_the_original_extension() {
        // Two images sharing a stem must not share a sidecar.
        assert_eq!(
            sidecar_path(Path::new("E:/cat/a.png")),
            PathBuf::from("E:/cat/a.png.splat")
        );
        assert_ne!(
            sidecar_path(Path::new("E:/cat/a.png")),
            sidecar_path(Path::new("E:/cat/a.jpg"))
        );
    }

    #[test]
    fn image_suffixes_are_matched_case_insensitively() {
        assert!(is_image(Path::new("a.PNG")));
        assert!(is_image(Path::new("a.jpeg")));
        assert!(!is_image(Path::new("a.txt")));
        assert!(!is_image(Path::new("a.splat")));
        assert!(!is_image(Path::new("noextension")));
    }

    #[test]
    fn srgb_conversion_pins_both_ends_and_the_knee() {
        assert!((srgb_to_linear(0.0)).abs() < 1.0e-6);
        assert!((srgb_to_linear(1.0) - 1.0).abs() < 1.0e-6);
        // Mid grey is famously ~0.214 in linear light; a wrong branch here
        // would wash out every fit.
        assert!((srgb_to_linear(0.5) - 0.2140).abs() < 1.0e-3);
    }

    #[test]
    fn a_missing_sidecar_is_not_current() {
        assert!(!is_current(
            Path::new("E:/definitely/absent.splat"),
            Path::new("E:/definitely/absent.png"),
            0.02
        ));
    }
}
