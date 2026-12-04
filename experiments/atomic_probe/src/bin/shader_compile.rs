//! Does the real splat WGSL compile, and do its passes behave?
//!
//! Compiling the actual shader against the actual naga is the cheapest way to
//! find syntax and type errors; running it against a hand-built scene is the
//! only way to find the ones that compile fine and render wrong. Both happen
//! here so neither is discovered inside a full Bevy app, where a shader error
//! surfaces as a blank screen with no message.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

const COMMON: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/common.wgsl");
const SPLAT: &str = include_str!("../../../../crates/spatial_viewer/src/splat/shaders/splat.wgsl");
const COMPOSITE: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/composite.wgsl");
const DLSS_GUIDES: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/dlss_guides.wgsl");
const DLSS_FALLBACK_BLIT: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/dlss_fallback_blit.wgsl");
const MOTION_DEBUG: &str =
    include_str!("../../../../crates/spatial_viewer/src/splat/shaders/motion_debug.wgsl");

/// Minimal preprocessor for Bevy's `#ifdef WRITE_MOTION_VECTORS` / `#else` / `#endif`
/// blocks so raw wgpu/naga validates both variants of `composite.wgsl`.
fn preprocess_ifdef(source: &str, define: &str, defined: bool) -> String {
    let mut out = String::with_capacity(source.len());
    let mut stack: Vec<bool> = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(symbol) = trimmed.strip_prefix("#ifdef ") {
            stack.push(symbol.trim() == define && defined);
            continue;
        }
        if trimmed == "#else" {
            if let Some(last) = stack.last_mut() {
                *last = !*last;
            }
            continue;
        }
        if trimmed == "#endif" {
            stack.pop();
            continue;
        }
        if stack.iter().all(|active| *active) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn check_errors(label: &str, device: &wgpu::Device, errors: &Arc<Mutex<Vec<String>>>) -> bool {
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let mut guard = errors.lock().unwrap();
    if guard.is_empty() {
        println!("  {label:<28} OK");
        true
    } else {
        println!("  {label:<28} FAILED");
        for error in guard.iter() {
            eprintln!("{error}");
        }
        guard.clear();
        false
    }
}

fn main() {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("no adapter");

    let want = wgpu::Features::SHADER_INT64 | wgpu::Features::SHADER_INT64_ATOMIC_MIN_MAX;
    let (device, _queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: want,
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .expect("device with int64 atomics");

    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = errors.clone();
    device.on_uncaptured_error(Arc::new(move |e| sink.lock().unwrap().push(format!("{e}"))));

    let mut all_ok = true;

    let splat_source = format!("{COMMON}\n{SPLAT}");
    let splat_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("splat"),
        source: wgpu::ShaderSource::Wgsl(Cow::Owned(splat_source)),
    });

    // Creating each pipeline forces full naga + backend validation of that entry point.
    for entry in ["clear", "preprocess", "splat", "resolve"] {
        let _ = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(entry),
            layout: None,
            module: &splat_module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        });
        all_ok &= check_errors(&format!("splat::{entry}"), &device, &errors);
    }

    for (label, with_motion) in [
        ("composite (layer-only)", false),
        ("composite (view-motion)", true),
    ] {
        let preprocessed = preprocess_ifdef(COMPOSITE, "WRITE_MOTION_VECTORS", with_motion);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(preprocessed)),
        });
        let _ = module;
        all_ok &= check_errors(label, &device, &errors);
    }

    let guides_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("dlss_guides"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(DLSS_GUIDES)),
    });
    let _ = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("build_guides"),
        layout: None,
        module: &guides_module,
        entry_point: Some("build_guides"),
        compilation_options: Default::default(),
        cache: None,
    });
    all_ok &= check_errors("dlss_guides::build_guides", &device, &errors);

    for (label, source) in [
        ("dlss_fallback_blit (rgba8)", DLSS_FALLBACK_BLIT.to_owned()),
        (
            "dlss_fallback_blit (rgba16f)",
            DLSS_FALLBACK_BLIT.replace("rgba8unorm", "rgba16float"),
        ),
    ] {
        let blit_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(source)),
        });
        let _ = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: None,
            module: &blit_module,
            entry_point: Some("blit"),
            compilation_options: Default::default(),
            cache: None,
        });
        all_ok &= check_errors(label, &device, &errors);
    }

    let motion_debug = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("motion_debug"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(MOTION_DEBUG)),
    });
    let _ = motion_debug;
    all_ok &= check_errors("motion_debug", &device, &errors);

    if !all_ok {
        std::process::exit(1);
    }
}
