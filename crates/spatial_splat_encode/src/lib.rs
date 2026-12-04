//! Gaussian fitting for `.splat` sidecars.
//!
//! The binary in `main.rs` is a thin CLI over this; the fitting itself lives
//! here so integration tests can drive it directly against a real GPU.

mod fitter;

pub use fitter::{FitSettings, FitTarget, Fitter};
