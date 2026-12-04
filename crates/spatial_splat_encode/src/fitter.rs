//! GPU-side gaussian fitting: drives `fit.wgsl` to convergence for one image.

use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};
use spatial_splat::{PackedGaussian, SplatHeader};
use wgpu::util::DeviceExt;

/// Trainable scalars per gaussian, matching `PARAMS_PER_GAUSSIAN` in the shader.
const PARAMS_PER_GAUSSIAN: usize = 9;
const WORKGROUP_SIZE: u32 = 64;
/// Gaussians are truncated at three standard deviations, matching
/// `GAUSSIAN_TRUNCATION_STD` in the shader and the reference implementation.
const GAUSSIAN_TRUNCATION_STD: f32 = 3.0;
/// How far a gaussian may grow, as a multiple of the initial grid spacing.
///
/// This exists to keep the splat window affordable: a window covers
/// `(2r+1)^2` pixels, so allowing an arbitrary scale would make the fit
/// quadratically more expensive. Capping growth here and sizing the window to
/// match keeps the two consistent — a gaussian can never have tails outside
/// the window it is evaluated in.
const MAX_SCALE_IN_SPACINGS: f32 = 2.5;

/// Smallest scale the fit uses, mirroring the floor in `fit.wgsl`'s
/// `load_gaussian`. Kept here so `pack` stores exactly the geometry the fit
/// optimized against rather than the raw trained parameter.
const MIN_FITTED_SCALE: f32 = 0.35;

/// Knobs for one fit.
#[derive(Clone, Copy, Debug)]
pub struct FitSettings {
    /// Gaussians per source texel.
    ///
    /// More gaussians is the cheap axis, and by a wider margin than it first
    /// appears: each one covers less area, so its fitting window shrinks, and
    /// a denser fit converges in FEWER iterations as well. Measured on one
    /// image, holding everything else fixed:
    ///
    ///   quality  iterations  gaussians     dB   vs BC7   time
    ///      0.04         600      31458   35.2    0.54x   2.5s
    ///      0.05         300      39322   36.3    0.68x   1.1s
    ///      0.06         300      47186   37.7    0.81x   1.1s
    ///      0.08         300      62915   40.2    1.08x   1.0s
    ///
    /// 0.06 is where this stops: 0.08 is better still, but crosses BC7's byte
    /// count and gives up the residency advantage that motivates the whole
    /// encoding. Across six catalog images this averages 39.4 dB.
    pub quality_fraction: f32,
    pub iterations: u32,
    pub learning_rate: f32,
    /// Longest side the fit runs at. Fitting at full resolution costs time
    /// proportional to pixel count for detail that a gaussian encoding at
    /// these densities cannot represent anyway.
    pub max_side: u32,
}

impl Default for FitSettings {
    fn default() -> Self {
        Self {
            quality_fraction: 0.06,
            // Quality now rises monotonically with iterations, so this is a
            // straight time/quality dial. It was NOT before: the fit peaked
            // near step 50 and then degraded, so 400 landed in a trough and
            // encoding longer produced a worse file.
            //
            // 300 rather than 600 because the denser fit above converges
            // sooner: at 0.06 the last 300 steps buy under 0.3 dB while
            // doubling encode time. Six catalog images take 6.1 s at these
            // settings against 23.6 s at 0.04/600, and score 1.9 dB HIGHER.
            iterations: 300,
            learning_rate: 0.05,
            max_side: 1024,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ShaderParams {
    width: u32,
    height: u32,
    gaussian_count: u32,
    window_radius: i32,
    learning_rate: f32,
    beta1: f32,
    beta2: f32,
    step: u32,
    total_steps: u32,
    /// Largest standard deviation a gaussian may reach, in fit pixels. The
    /// splat window is sized from this, so the shader must clamp to it or a
    /// gaussian's tails would fall outside the window it is evaluated in.
    max_scale: f32,
    _padding: [u32; 3],
}

/// An image reduced to the linear RGB the fit works in.
pub struct FitTarget {
    pub width: u32,
    pub height: u32,
    /// Row-major, 3 floats per pixel, linear (not sRGB-encoded).
    pub pixels: Vec<f32>,
    /// Dimensions before any downscale, recorded in the sidecar so the
    /// renderer knows the aspect the gaussians were fitted to.
    pub source_width: u32,
    pub source_height: u32,
}

/// Owns the GPU objects, so a batch run builds pipelines once and reuses them.
pub struct Fitter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    forward: wgpu::ComputePipeline,
    compute_error: wgpu::ComputePipeline,
    backward: wgpu::ComputePipeline,
    apply_gradients: wgpu::ComputePipeline,
    clear_accumulators: wgpu::ComputePipeline,
}

impl Fitter {
    pub fn new() -> Result<Self> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .context("no GPU adapter available for fitting")?;

        // A single image's accumulators exceed the default 128 MiB binding
        // limit, so the real device limits are requested up front.
        let limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("splat fitter"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::Performance,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            trace: wgpu::Trace::Off,
        }))
        .context("could not create fitting device")?;

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fit.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("fit.wgsl").into()),
        });

        let storage = |read_only: bool| wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let entries: Vec<wgpu::BindGroupLayoutEntry> = (0..9)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: match binding {
                    0 => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    2 => storage(true),
                    _ => storage(false),
                },
                count: None,
            })
            .collect();

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fit binds"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fit layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });

        let pipeline = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };

        Ok(Self {
            forward: pipeline("forward"),
            compute_error: pipeline("compute_error"),
            backward: pipeline("backward"),
            apply_gradients: pipeline("apply_gradients"),
            clear_accumulators: pipeline("clear_accumulators"),
            layout,
            device,
            queue,
        })
    }

    /// Fits `target` and returns the gaussians plus the header describing them.
    ///
    /// Gaussians come back sorted by descending contribution, so any prefix is
    /// a valid lower-quality render.
    pub fn fit(
        &self,
        target: &FitTarget,
        settings: FitSettings,
    ) -> Result<(SplatHeader, Vec<PackedGaussian>)> {
        let pixels = (target.width * target.height) as usize;
        anyhow::ensure!(pixels > 0, "cannot fit an empty image");

        let count = gaussian_count_for(pixels, settings.quality_fraction);
        let (mut params, window_radius, max_scale) = initial_parameters(target, count);

        let param_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("gaussian parameters"),
                contents: bytemuck::cast_slice(&params),
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
            });
        let target_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("target pixels"),
                contents: bytemuck::cast_slice(&target.pixels),
                usage: wgpu::BufferUsages::STORAGE,
            });

        let zeroed = |label: &str, len: usize| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (len * std::mem::size_of::<u32>()) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        };
        let accum_num = zeroed("accum numerator", pixels * 3);
        let accum_den = zeroed("accum denominator", pixels);
        let grads = zeroed("gradients", count * PARAMS_PER_GAUSSIAN);
        let moment1 = zeroed("adam m1", count * PARAMS_PER_GAUSSIAN);
        let moment2 = zeroed("adam m2", count * PARAMS_PER_GAUSSIAN);
        let pixel_error = zeroed("pixel error", pixels);

        let uniform = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fit params"),
            size: std::mem::size_of::<ShaderParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let buffers = [
            uniform.as_entire_binding(),
            param_buffer.as_entire_binding(),
            target_buffer.as_entire_binding(),
            accum_num.as_entire_binding(),
            accum_den.as_entire_binding(),
            grads.as_entire_binding(),
            moment1.as_entire_binding(),
            moment2.as_entire_binding(),
            pixel_error.as_entire_binding(),
        ];
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fit binds"),
            layout: &self.layout,
            entries: &buffers
                .iter()
                .enumerate()
                .map(|(binding, resource)| wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: resource.clone(),
                })
                .collect::<Vec<_>>(),
        });

        let clear_threads = (pixels.max(count * PARAMS_PER_GAUSSIAN)) as u32;
        for step in 0..settings.iterations {
            self.queue.write_buffer(
                &uniform,
                0,
                bytemuck::bytes_of(&ShaderParams {
                    width: target.width,
                    height: target.height,
                    gaussian_count: count as u32,
                    window_radius,
                    learning_rate: settings.learning_rate,
                    beta1: 0.9,
                    beta2: 0.999,
                    step,
                    total_steps: settings.iterations,
                    max_scale,
                    _padding: [0; 3],
                }),
            );

            let mut encoder = self.device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_bind_group(0, &bind_group, &[]);

                // Every pass reads what the previous one wrote, and wgpu
                // inserts the barriers between dispatches in one pass.
                pass.set_pipeline(&self.clear_accumulators);
                pass.dispatch_workgroups(groups(clear_threads), 1, 1);
                pass.set_pipeline(&self.forward);
                pass.dispatch_workgroups(groups(count as u32), 1, 1);
                pass.set_pipeline(&self.backward);
                pass.dispatch_workgroups(groups(count as u32), 1, 1);
                pass.set_pipeline(&self.apply_gradients);
                pass.dispatch_workgroups(groups((count * PARAMS_PER_GAUSSIAN) as u32), 1, 1);
            }
            self.queue.submit([encoder.finish()]);

            // Opt-in per-step trace, so the loss trajectory inside ONE run is
            // observable. Comparing separate runs of different lengths cannot
            // show it: the cosine anneal makes each length a different
            // schedule, so those are points from different experiments.
            if std::env::var_os("SPLAT_FIT_TRACE").is_some()
                && (step % 50 == 0 || step + 1 == settings.iterations)
            {
                let mse = self.measure_error(
                    &bind_group,
                    &uniform,
                    &pixel_error,
                    target,
                    count,
                    window_radius,
                    max_scale,
                    settings,
                )?;
                eprintln!("  step {step:4}  psnr {:.2} dB", -10.0 * mse.log10());
            }
        }

        // One last forward pass with the trained parameters, so the reported
        // error describes what will actually be stored.
        let fit_mse = self.measure_error(
            &bind_group,
            &uniform,
            &pixel_error,
            target,
            count,
            window_radius,
            max_scale,
            settings,
        )?;

        params = self.read_back(&param_buffer, count * PARAMS_PER_GAUSSIAN)?;
        let mut gaussians = pack(&params, count, target.width, target.height, max_scale);
        spatial_splat::sort_by_contribution(&mut gaussians);

        let records = bytemuck::cast_slice::<PackedGaussian, u8>(&gaussians);
        Ok((
            SplatHeader {
                gaussian_count: gaussians.len() as u32,
                source_width: target.source_width.min(u16::MAX as u32) as u16,
                source_height: target.source_height.min(u16::MAX as u32) as u16,
                quality_fraction: settings.quality_fraction,
                fit_mse,
                records_crc32: crc32_of(records),
            },
            gaussians,
        ))
    }

    /// Runs clear + forward + error once and returns mean squared error.
    #[allow(clippy::too_many_arguments)]
    fn measure_error(
        &self,
        bind_group: &wgpu::BindGroup,
        uniform: &wgpu::Buffer,
        pixel_error: &wgpu::Buffer,
        target: &FitTarget,
        count: usize,
        window_radius: i32,
        max_scale: f32,
        settings: FitSettings,
    ) -> Result<f32> {
        let pixels = (target.width * target.height) as usize;
        self.queue.write_buffer(
            uniform,
            0,
            bytemuck::bytes_of(&ShaderParams {
                width: target.width,
                height: target.height,
                gaussian_count: count as u32,
                window_radius,
                learning_rate: settings.learning_rate,
                beta1: 0.9,
                beta2: 0.999,
                step: settings.iterations,
                total_steps: settings.iterations,
                max_scale,
                _padding: [0; 3],
            }),
        );

        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_bind_group(0, bind_group, &[]);
            pass.set_pipeline(&self.clear_accumulators);
            pass.dispatch_workgroups(groups(pixels.max(count * PARAMS_PER_GAUSSIAN) as u32), 1, 1);
            pass.set_pipeline(&self.forward);
            pass.dispatch_workgroups(groups(count as u32), 1, 1);
            pass.set_pipeline(&self.compute_error);
            pass.dispatch_workgroups(groups(pixels as u32), 1, 1);
        }
        self.queue.submit([encoder.finish()]);

        // Summed on the CPU: the shader writes one exact f32 per pixel, and an
        // f64 sum avoids both the fixed-point quantization that made a
        // converged fit report an infinite PSNR and the cancellation a naive
        // GPU float reduction would add.
        let per_pixel = self.read_back(pixel_error, pixels)?;
        let total: f64 = per_pixel.iter().map(|&error| error as f64).sum();
        anyhow::ensure!(
            total.is_finite(),
            "fit diverged: squared error summed to {total} over {pixels} pixels"
        );
        Ok((total / (pixels * 3) as f64) as f32)
    }

    fn read_back(&self, buffer: &wgpu::Buffer, len: usize) -> Result<Vec<f32>> {
        Ok(bytemuck::cast_slice(&self.read_bytes(buffer, len)?).to_vec())
    }

    fn read_bytes(&self, buffer: &wgpu::Buffer, len: usize) -> Result<Vec<u8>> {
        let size = (len * std::mem::size_of::<u32>()) as u64;
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, size);
        self.queue.submit([encoder.finish()]);

        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        let bytes = slice.get_mapped_range().to_vec();
        staging.unmap();
        Ok(bytes)
    }
}

fn groups(threads: u32) -> u32 {
    threads.div_ceil(WORKGROUP_SIZE).max(1)
}

/// How many gaussians a fit of this size gets.
///
/// The ceiling is a guard against a pathological request, not a quality
/// judgement -- the file format stores the count as a `u32`. It was 200_000,
/// which silently became the BINDING constraint as soon as the fit ran above
/// 1024px: a 2048px fit at any quality from 0.12 upward landed on exactly
/// 200_000 gaussians, so raising `--quality` did nothing and the result was
/// WORSE than the same quality at 1024px (33.7 dB against 36.7) because the
/// same budget had to cover four times the pixels. A clamp that changes the
/// answer without saying so is worse than no clamp.
fn gaussian_count_for(pixels: usize, quality_fraction: f32) -> usize {
    /// One gaussian per texel is already past the point where the encoding
    /// makes sense -- it costs more than storing the pixels -- so this is the
    /// honest upper bound on a sane request.
    const MAX_GAUSSIANS: usize = 2_000_000;
    ((pixels as f32 * quality_fraction).ceil() as usize).clamp(64, MAX_GAUSSIANS)
}

/// Seeds gaussians on a regular grid, coloured by the image underneath.
///
/// Starting from the image rather than from noise is what lets a few hundred
/// iterations converge: the colours are already approximately right and the
/// optimizer only has to move and reshape.
fn initial_parameters(target: &FitTarget, count: usize) -> (Vec<f32>, i32, f32) {
    let grid = (count as f32).sqrt().ceil().max(1.0);
    let spacing_x = target.width as f32 / grid;
    let spacing_y = target.height as f32 / grid;
    let spacing = spacing_x.max(spacing_y);

    let mut params = Vec::with_capacity(count * PARAMS_PER_GAUSSIAN);
    for index in 0..count {
        let cell_x = (index as f32) % grid;
        let cell_y = (index as f32 / grid).floor();
        let x = (cell_x + 0.5) * spacing_x;
        let y = (cell_y + 0.5) * spacing_y;

        let px = (x as u32).min(target.width.saturating_sub(1)) as usize;
        let py = (y as u32).min(target.height.saturating_sub(1)) as usize;
        let base = (py * target.width as usize + px) * 3;
        let color = [
            target.pixels[base],
            target.pixels[base + 1],
            target.pixels[base + 2],
        ];

        params.push(x);
        params.push(y);
        // Slightly under the grid spacing, so neighbours overlap enough to
        // cover the image without one gaussian smearing across many cells.
        params.push((spacing * 0.6).max(0.5).ln());
        params.push((spacing * 0.6).max(0.5).ln());
        params.push(0.0);
        for channel in color {
            params.push(logit(channel));
        }
        // Starts high: an initially transparent field has almost no gradient
        // to climb out of.
        params.push(2.0);
    }

    // The window must cover the 3-sigma footprint of the *largest* gaussian
    // the fit can produce, not the smallest one it starts with. Sizing it from
    // the initial spacing clips the tails of every gaussian that grows, and
    // the fit then optimizes against a truncated reconstruction — worst at the
    // image border, where the clipped side has no neighbour to compensate.
    //
    // MAX_FITTED_SCALE mirrors the ceiling `load_gaussian` clamps to, and the
    // scale is additionally capped so a gaussian cannot outgrow its window.
    let max_scale = spacing * MAX_SCALE_IN_SPACINGS;
    let window_radius = (max_scale * GAUSSIAN_TRUNCATION_STD)
        .ceil()
        .clamp(3.0, 48.0) as i32;
    (params, window_radius, max_scale)
}

fn logit(value: f32) -> f32 {
    let clamped = value.clamp(1.0e-4, 1.0 - 1.0e-4);
    (clamped / (1.0 - clamped)).ln()
}

/// Converts trained parameters into stored records.
///
/// The fit works in the pixel grid of a possibly-downscaled copy, but the
/// format stores normalized geometry so a reader never has to know which
/// resolution produced it. Positions are divided by the fit grid; scales by
/// its longer side, so a circular gaussian stays circular.
///
/// **Scales are clamped to exactly what the fit used.** `load_gaussian` in
/// `fit.wgsl` clamps every scale to `[MIN_FITTED_SCALE, max_scale]` before
/// rendering, so the trained log-scale outside that range is a value the
/// optimizer never had to keep sane -- an unclamped parameter can sit at any
/// magnitude because the clamp made its gradient zero. Storing the raw value
/// wrote scales up to 7e11 px on a 1024 px grid, and any reader honouring them
/// drew a different image than the encoder measured. Measured on a real fit:
/// 5.0% of gaussians were stored above the fit's own ceiling.
fn pack(
    params: &[f32],
    count: usize,
    fit_width: u32,
    fit_height: u32,
    max_scale: f32,
) -> Vec<PackedGaussian> {
    let width = fit_width.max(1) as f32;
    let height = fit_height.max(1) as f32;
    let longest = width.max(height);
    let clamp_log_scale = |log_scale: f32| {
        let linear = log_scale.exp().clamp(MIN_FITTED_SCALE, max_scale);
        // Back to a log, then normalized by the longer side.
        linear.ln() - longest.ln()
    };
    (0..count)
        .map(|index| {
            let p = &params[index * PARAMS_PER_GAUSSIAN..(index + 1) * PARAMS_PER_GAUSSIAN];
            PackedGaussian::new(
                [p[0] / width, p[1] / height],
                [clamp_log_scale(p[2]), clamp_log_scale(p[3])],
                p[4],
                [sigmoid(p[5]), sigmoid(p[6]), sigmoid(p[7])],
                sigmoid(p[8]),
            )
        })
        .collect()
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x.clamp(-30.0, 30.0)).exp())
}

/// Mirrors the checksum in `spatial_splat`, which keeps it private.
fn crc32_of(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {

    /// The stored geometry must be geometry the fit actually used.
    ///
    /// `load_gaussian` clamps every scale before rendering, so a parameter
    /// outside that range has had zero gradient and can sit at any magnitude.
    /// Storing it raw wrote scales up to 7e11 px on a 1024 px grid and made an
    /// independent renderer disagree with the encoder's own PSNR by 7 dB.
    #[test]
    fn packing_stores_only_scales_the_fit_could_use() {
        let count = 4;
        let max_scale = 12.0_f32;
        let mut params = vec![0.0_f32; count * PARAMS_PER_GAUSSIAN];
        // Two runaway scales (far above and far below the clamp) alongside two
        // legitimate ones, which is exactly the mix a real fit produces.
        let log_scales = [40.0_f32, -40.0, 1.0, 2.0];
        for (index, log_scale) in log_scales.iter().enumerate() {
            let base = index * PARAMS_PER_GAUSSIAN;
            params[base] = 10.0;
            params[base + 1] = 10.0;
            params[base + 2] = *log_scale;
            params[base + 3] = *log_scale;
        }

        let packed = pack(&params, count, 1024, 736, max_scale);

        let longest = 1024.0_f32;
        for gaussian in &packed {
            let [log_x, log_y] = gaussian.log_scale();
            for log in [log_x, log_y] {
                let pixels = log.exp() * longest;
                assert!(
                    pixels.is_finite(),
                    "stored scale must be finite, got {pixels}"
                );
                // f16 quantization moves the value slightly, so the bound is
                // checked with a tolerance rather than exactly.
                assert!(
                    pixels <= max_scale * 1.01,
                    "stored scale {pixels} px exceeds the fit ceiling {max_scale} px"
                );
                assert!(
                    pixels >= MIN_FITTED_SCALE * 0.99,
                    "stored scale {pixels} px is below the fit floor {MIN_FITTED_SCALE} px"
                );
            }
        }
    }

    use super::*;

    #[test]
    fn gaussian_count_tracks_the_quality_fraction() {
        assert_eq!(gaussian_count_for(1_000_000, 0.02), 20_000);
        assert_eq!(gaussian_count_for(1_000_000, 0.05), 50_000);
    }

    #[test]
    fn tiny_images_still_get_a_usable_number_of_gaussians() {
        // 2% of a thumbnail rounds to almost nothing; the floor keeps the fit
        // from degenerating into a handful of blobs.
        assert_eq!(gaussian_count_for(100, 0.02), 64);
    }

    #[test]
    fn seeded_colours_come_from_the_image() {
        // A uniformly red image must seed uniformly red gaussians, whatever
        // the grid lands on.
        let target = FitTarget {
            width: 8,
            height: 8,
            pixels: (0..64).flat_map(|_| [1.0, 0.0, 0.0]).collect(),
            source_width: 8,
            source_height: 8,
        };
        let (params, radius, max_scale) = initial_parameters(&target, 16);

        // The window must cover the 3-sigma tail of the largest gaussian the
        // fit can produce; a smaller window clips tails and the fit optimizes
        // against a truncated reconstruction.
        assert!(radius >= 3);
        assert!(
            radius as f32 >= max_scale * GAUSSIAN_TRUNCATION_STD - 1.0,
            "window {radius} cannot hold 3 sigma of a {max_scale} scale"
        );
        for index in 0..16 {
            let p = &params[index * PARAMS_PER_GAUSSIAN..(index + 1) * PARAMS_PER_GAUSSIAN];
            assert!(sigmoid(p[5]) > 0.99, "red channel was {}", sigmoid(p[5]));
            assert!(sigmoid(p[6]) < 0.01);
            assert!(sigmoid(p[7]) < 0.01);
            // Means must land inside the image.
            assert!((0.0..8.0).contains(&p[0]) && (0.0..8.0).contains(&p[1]));
        }
    }

    #[test]
    fn logit_and_sigmoid_round_trip() {
        for value in [0.05f32, 0.5, 0.95] {
            assert!((sigmoid(logit(value)) - value).abs() < 1.0e-4);
        }
    }

    #[test]
    fn logit_survives_saturated_channels() {
        // A pure black or pure white pixel is common and must not produce an
        // infinite parameter that poisons the whole fit.
        assert!(logit(0.0).is_finite());
        assert!(logit(1.0).is_finite());
    }
}
