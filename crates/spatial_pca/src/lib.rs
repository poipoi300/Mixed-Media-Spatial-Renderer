//! Fit, persist, and reuse a PCA basis for vectors in one layout space.

mod solver;

use std::fmt;

use nalgebra::DMatrix;
use serde::{Deserialize, Serialize};

const NORMALIZATION_FLOOR: f64 = 1e-12;
const SIGN_TOLERANCE: f64 = 1e-6;
const MAX_COMPONENTS: usize = 32;
const DEFAULT_AXES: [usize; 3] = [0, 1, 2];

/// Identifies vectors that share a model and dimensionality.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LayoutSpaceId {
    pub model_id: String,
    pub dim: usize,
}

/// Fitted PCA state. Persist this frame to preserve the orientation of tied PCs.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PcaFrame {
    pub layout_space_id: LayoutSpaceId,
    pub mean: Vec<f64>,
    /// The matrix V, stored as one row per input feature, with PCs as columns.
    pub components: Vec<Vec<f64>>,
    /// Singular values in descending order, for retained components only.
    pub singular_values: Vec<f64>,
    pub explained_variance_ratio: Vec<f64>,
    /// Numerical rank before capping the number of retained components.
    pub rank: usize,
    pub scale: f64,
    pub fit_baseline_residual: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PcaError {
    EmptyCohort,
    ZeroDimension,
    DimensionMismatch { expected: usize, actual: usize },
    NonFiniteVector,
    UnavailableComponent { index: usize, retained: usize },
    InvalidFrameShape,
    SvdDidNotConverge,
}

impl fmt::Display for PcaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCohort => write!(formatter, "the vector cohort is empty"),
            Self::ZeroDimension => write!(formatter, "the layout space dimension is zero"),
            Self::DimensionMismatch { expected, actual } => {
                write!(
                    formatter,
                    "expected vector dimension {expected}, got {actual}"
                )
            }
            Self::NonFiniteVector => write!(formatter, "vector values must be finite"),
            Self::UnavailableComponent { index, retained } => {
                write!(
                    formatter,
                    "component index {index} is outside the {retained} retained PCs"
                )
            }
            Self::InvalidFrameShape => write!(formatter, "PCA frame dimensions are inconsistent"),
            Self::SvdDidNotConverge => write!(
                formatter,
                "PCA singular value decomposition did not converge"
            ),
        }
    }
}

impl std::error::Error for PcaError {}

impl PcaFrame {
    /// Fits a frame to a nonempty cohort from the stated layout space.
    pub fn fit(
        layout_space_id: LayoutSpaceId,
        vectors: &[impl AsRef<[f64]>],
    ) -> Result<Self, PcaError> {
        Self::fit_vectors(layout_space_id, vectors)
    }

    /// Fits a frame to compact vectors, widening each row during normalization.
    pub fn fit_f32(
        layout_space_id: LayoutSpaceId,
        vectors: &[impl AsRef<[f32]>],
    ) -> Result<Self, PcaError> {
        Self::fit_vectors(layout_space_id, vectors)
    }

    fn fit_vectors<T: Copy + Into<f64>>(
        layout_space_id: LayoutSpaceId,
        vectors: &[impl AsRef<[T]>],
    ) -> Result<Self, PcaError> {
        if vectors.is_empty() {
            return Err(PcaError::EmptyCohort);
        }
        let dim = layout_space_id.dim;
        if dim == 0 {
            return Err(PcaError::ZeroDimension);
        }

        let mut centered = vectors
            .iter()
            .map(|vector| normalize(vector.as_ref(), dim))
            .collect::<Result<Vec<_>, _>>()?;
        let mut mean = vec![0.0; dim];
        for row in &centered {
            for (sum, value) in mean.iter_mut().zip(row) {
                *sum += value;
            }
        }
        for value in &mut mean {
            *value /= centered.len() as f64;
        }
        for row in &mut centered {
            for (value, mean) in row.iter_mut().zip(&mean) {
                *value -= mean;
            }
        }

        let matrix = DMatrix::from_fn(centered.len(), dim, |row, col| centered[row][col]);
        // The full cohort energy includes discarded components and any unsampled tail.
        let total_energy = matrix.norm_squared();
        let (singular_values, v_t) = solver::decompose(matrix)?;
        let rank = solver::numerical_rank(&singular_values);
        let retained = rank.min(MAX_COMPONENTS);

        let mut components = vec![vec![0.0; retained]; dim];
        for pc in 0..retained {
            let column = v_t.row(pc);
            let max_abs = column.iter().map(|value| value.abs()).fold(0.0, f64::max);
            let pivot = column
                .iter()
                .find(|value| value.abs() >= max_abs - SIGN_TOLERANCE)
                .expect("a singular vector has a maximum absolute entry");
            let sign = if *pivot < 0.0 { -1.0 } else { 1.0 };
            for (row, value) in components.iter_mut().zip(column.iter()) {
                row[pc] = sign * value;
            }
        }

        let singular_values = singular_values[..retained].to_vec();
        let explained_variance_ratio = singular_values
            .iter()
            .map(|value| value * value / total_energy)
            .collect();
        let mut frame = Self {
            layout_space_id,
            mean,
            components,
            singular_values,
            explained_variance_ratio,
            rank,
            scale: 1.0,
            fit_baseline_residual: 0.0,
        };

        let mut radii = Vec::with_capacity(centered.len());
        let mut residual_sum = 0.0;
        for row in &centered {
            let scores = frame.scores(row, DEFAULT_AXES);
            radii.push(squared_norm(&scores).sqrt());
            residual_sum += frame.relative_residual(row, scores);
        }
        let radius = quantile_type7(&radii, 0.95).expect("fit cohort is nonempty and finite");
        if rank > 0 && radius >= 1e-9 {
            frame.scale = 12.0 / radius;
        }
        frame.fit_baseline_residual = residual_sum / centered.len() as f64;
        Ok(frame)
    }

    /// Projects a cohort onto the first three PCs with exact zero padding.
    pub fn project_3d(&self, vectors: &[impl AsRef<[f64]>]) -> Result<Vec<[f64; 3]>, PcaError> {
        self.project_selected_axes(vectors, DEFAULT_AXES)
    }

    /// Projects compact vectors onto the first three PCs with exact zero padding.
    pub fn project_3d_f32(&self, vectors: &[impl AsRef<[f32]>]) -> Result<Vec<[f64; 3]>, PcaError> {
        self.project_selected_axes_f32(vectors, DEFAULT_AXES)
    }

    /// Projects a cohort onto zero-based PC indices using the fitted scale.
    pub fn project_selected_axes(
        &self,
        vectors: &[impl AsRef<[f64]>],
        axes: [usize; 3],
    ) -> Result<Vec<[f64; 3]>, PcaError> {
        self.project_axes(vectors, axes)
    }

    /// Projects compact vectors onto zero-based PC indices using the fitted scale.
    pub fn project_selected_axes_f32(
        &self,
        vectors: &[impl AsRef<[f32]>],
        axes: [usize; 3],
    ) -> Result<Vec<[f64; 3]>, PcaError> {
        self.project_axes(vectors, axes)
    }

    fn project_axes<T: Copy + Into<f64>>(
        &self,
        vectors: &[impl AsRef<[T]>],
        axes: [usize; 3],
    ) -> Result<Vec<[f64; 3]>, PcaError> {
        self.validate_shape()?;
        self.validate_axes(axes)?;
        vectors
            .iter()
            .map(|vector| self.transform(vector.as_ref(), axes))
            .collect()
    }

    /// Transforms one out-of-sample vector from the frame's layout space.
    pub fn transform_3d(&self, vector: &[f64]) -> Result<[f64; 3], PcaError> {
        self.transform_selected_axes(vector, DEFAULT_AXES)
    }

    /// Transforms one out-of-sample vector using the selected zero-based PCs.
    pub fn transform_selected_axes(
        &self,
        vector: &[f64],
        axes: [usize; 3],
    ) -> Result<[f64; 3], PcaError> {
        self.validate_shape()?;
        self.validate_axes(axes)?;
        self.transform(vector, axes)
    }

    /// Mean relative reconstruction error against the default three-PC subspace.
    pub fn residual_energy(&self, vectors: &[impl AsRef<[f64]>]) -> Result<f64, PcaError> {
        self.residual_for(vectors)
    }

    /// Mean relative reconstruction error for compact vectors.
    pub fn residual_energy_f32(&self, vectors: &[impl AsRef<[f32]>]) -> Result<f64, PcaError> {
        self.residual_for(vectors)
    }

    fn residual_for<T: Copy + Into<f64>>(
        &self,
        vectors: &[impl AsRef<[T]>],
    ) -> Result<f64, PcaError> {
        self.validate_shape()?;
        if vectors.is_empty() {
            return Err(PcaError::EmptyCohort);
        }
        let mut sum = 0.0;
        for vector in vectors {
            let centered = self.center(vector.as_ref())?;
            sum += self.relative_residual(&centered, self.scores(&centered, DEFAULT_AXES));
        }
        Ok(sum / vectors.len() as f64)
    }

    /// Reports whether the out-of-sample residual exceeds the fit baseline by 0.15.
    pub fn refit_recommended(&self, out_of_sample_residual: f64) -> bool {
        out_of_sample_residual > self.fit_baseline_residual + 0.15
    }

    fn validate_shape(&self) -> Result<(), PcaError> {
        let dim = self.layout_space_id.dim;
        let retained = self.rank.min(MAX_COMPONENTS);
        if dim == 0
            || self.rank > dim
            || self.mean.len() != dim
            || self.components.len() != dim
            || self.components.iter().any(|row| row.len() != retained)
            || self.singular_values.len() != retained
            || self.explained_variance_ratio.len() != retained
        {
            return Err(PcaError::InvalidFrameShape);
        }
        Ok(())
    }

    fn validate_axes(&self, axes: [usize; 3]) -> Result<(), PcaError> {
        let retained = self.rank.min(MAX_COMPONENTS);
        if axes != DEFAULT_AXES {
            if let Some(index) = axes.into_iter().find(|&index| index >= retained) {
                return Err(PcaError::UnavailableComponent { index, retained });
            }
        }
        Ok(())
    }

    fn center<T: Copy + Into<f64>>(&self, vector: &[T]) -> Result<Vec<f64>, PcaError> {
        let mut centered = normalize(vector, self.layout_space_id.dim)?;
        for (value, mean) in centered.iter_mut().zip(&self.mean) {
            *value -= mean;
        }
        Ok(centered)
    }

    fn transform<T: Copy + Into<f64>>(
        &self,
        vector: &[T],
        axes: [usize; 3],
    ) -> Result<[f64; 3], PcaError> {
        let centered = self.center(vector)?;
        Ok(self.scores(&centered, axes).map(|value| value * self.scale))
    }

    fn scores(&self, centered: &[f64], axes: [usize; 3]) -> [f64; 3] {
        let retained = self.rank.min(MAX_COMPONENTS);
        axes.map(|axis| {
            if axis >= retained {
                return 0.0;
            }
            self.components
                .iter()
                .zip(centered)
                .map(|(row, value)| row[axis] * value)
                .sum()
        })
    }

    fn relative_residual(&self, centered: &[f64], scores: [f64; 3]) -> f64 {
        let retained = self.rank.min(DEFAULT_AXES.len());
        let residual = self
            .components
            .iter()
            .zip(centered)
            .map(|(row, value)| {
                let reconstructed: f64 = row
                    .iter()
                    .zip(scores)
                    .take(retained)
                    .map(|(component, score)| component * score)
                    .sum();
                (value - reconstructed).powi(2)
            })
            .sum::<f64>();
        residual / squared_norm(centered).max(NORMALIZATION_FLOOR)
    }
}

/// Hyndman–Fan Type 7 quantile. Returns `None` for empty or invalid inputs.
pub fn quantile_type7(values: &[f64], probability: f64) -> Option<f64> {
    if values.is_empty()
        || !(0.0..=1.0).contains(&probability)
        || values.iter().any(|value| !value.is_finite())
    {
        return None;
    }

    let mut sorted = values.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    let index = (sorted.len() - 1) as f64 * probability;
    let lower = index.floor() as usize;
    let upper = index.ceil() as usize;
    let fraction = index.fract();
    Some((1.0 - fraction) * sorted[lower] + fraction * sorted[upper])
}

fn normalize<T: Copy + Into<f64>>(vector: &[T], dim: usize) -> Result<Vec<f64>, PcaError> {
    if vector.len() != dim {
        return Err(PcaError::DimensionMismatch {
            expected: dim,
            actual: vector.len(),
        });
    }
    let values = || vector.iter().copied().map(Into::into);
    if values().any(|value| !value.is_finite()) {
        return Err(PcaError::NonFiniteVector);
    }
    let largest = values().map(f64::abs).fold(0.0, f64::max);
    if largest == 0.0 {
        return Ok(vec![0.0; dim]);
    }

    // Scaling before squaring keeps the norm usable for all finite inputs.
    let scaled_norm = values()
        .map(|value| (value / largest).powi(2))
        .sum::<f64>()
        .sqrt();
    if largest < NORMALIZATION_FLOOR / scaled_norm {
        return Ok(values().map(|value| value / NORMALIZATION_FLOOR).collect());
    }
    Ok(values()
        .map(|value| (value / largest) / scaled_norm)
        .collect())
}

fn squared_norm(values: &[f64]) -> f64 {
    values.iter().map(|value| value * value).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_space(dim: usize) -> LayoutSpaceId {
        LayoutSpaceId {
            model_id: "test-space".into(),
            dim,
        }
    }

    #[test]
    fn validates_inputs_and_axis_selection() {
        assert_eq!(
            PcaFrame::fit(layout_space(2), &[] as &[[f64; 2]]),
            Err(PcaError::EmptyCohort)
        );
        assert_eq!(
            PcaFrame::fit(layout_space(0), &[[]]),
            Err(PcaError::ZeroDimension)
        );
        assert_eq!(
            PcaFrame::fit(layout_space(2), &[[1.0]]),
            Err(PcaError::DimensionMismatch {
                expected: 2,
                actual: 1
            }),
        );
        assert_eq!(
            PcaFrame::fit(layout_space(2), &[[1.0, f64::NAN]]),
            Err(PcaError::NonFiniteVector),
        );

        let frame = PcaFrame::fit(layout_space(2), &[[1.0, 0.0], [-1.0, 0.0]]).unwrap();
        assert_eq!(frame.transform_3d(&[1.0, 0.0]).unwrap(), [12.0, 0.0, 0.0]);
        assert_eq!(
            frame.transform_selected_axes(&[1.0, 0.0], [1, 0, 0]),
            Err(PcaError::UnavailableComponent {
                index: 1,
                retained: 1
            }),
        );
        assert_eq!(
            frame.transform_3d(&[1.0, f64::INFINITY]),
            Err(PcaError::NonFiniteVector),
        );
        assert_eq!(
            frame.residual_energy(&[] as &[[f64; 2]]),
            Err(PcaError::EmptyCohort)
        );
    }

    #[test]
    fn computes_finite_normalization_at_large_and_small_magnitudes() {
        let frame = PcaFrame::fit(layout_space(2), &[[1.0, 1.0], [-1.0, -1.0]]).unwrap();
        let unit = frame.transform_3d(&[1.0, 1.0]).unwrap();
        assert_eq!(frame.transform_3d(&[f64::MAX, f64::MAX]).unwrap(), unit);

        let tiny = frame.transform_3d(&[1e-13, 1e-13]).unwrap();
        assert!((tiny[0] - (0.1 * 2.0_f64.sqrt() * unit[0])).abs() < 1e-12);
    }

    #[test]
    fn keeps_scale_at_one_for_a_nonzero_rank_with_small_quantile() {
        let mut vectors = [[0.0]; 50];
        vectors[0] = [1.0];
        vectors[1] = [-1.0];
        let frame = PcaFrame::fit(layout_space(1), &vectors).unwrap();
        assert_eq!(frame.rank, 1);
        assert_eq!(frame.scale, 1.0);
    }

    #[test]
    fn quantile_supports_singletons_and_endpoints() {
        assert_eq!(quantile_type7(&[5.0], 0.95), Some(5.0));
        assert_eq!(quantile_type7(&[9.0, 1.0], 0.0), Some(1.0));
        assert_eq!(quantile_type7(&[9.0, 1.0], 1.0), Some(9.0));
        assert_eq!(quantile_type7(&[], 0.95), None);
        assert_eq!(quantile_type7(&[1.0, f64::INFINITY], 0.95), None);
        assert_eq!(quantile_type7(&[1.0], f64::NAN), None);
    }
}
