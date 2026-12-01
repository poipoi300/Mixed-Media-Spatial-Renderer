use nalgebra::{linalg::SVD, DMatrix};

use crate::{PcaError, MAX_COMPONENTS};

const EXACT_COHORT_LIMIT: usize = 5000;
const OVERSAMPLING: usize = 10;
const SEED: u64 = 42;
const POWER_ITERATIONS: usize = 4;

pub(super) fn decompose(matrix: DMatrix<f64>) -> Result<(Vec<f64>, DMatrix<f64>), PcaError> {
    if matrix.iter().all(|&value| value == 0.0) {
        return Ok((Vec::new(), DMatrix::zeros(0, matrix.ncols())));
    }
    if matrix.nrows() <= EXACT_COHORT_LIMIT {
        return thin_svd(matrix);
    }
    randomized_svd(matrix)
}

pub(super) fn numerical_rank(singular_values: &[f64]) -> usize {
    let leading = singular_values.first().copied().unwrap_or(0.0);
    singular_values
        .iter()
        .take_while(|&&value| value > rank_threshold(leading))
        .count()
}

fn rank_threshold(leading: f64) -> f64 {
    (1e-6 * leading).max(1e-9)
}

fn thin_svd(matrix: DMatrix<f64>) -> Result<(Vec<f64>, DMatrix<f64>), PcaError> {
    let svd = SVD::try_new(matrix, false, true, 5.0 * f64::EPSILON, 0)
        .ok_or(PcaError::SvdDidNotConverge)?;
    Ok((
        svd.singular_values.as_slice().to_vec(),
        svd.v_t
            .expect("the decomposition requested right singular vectors"),
    ))
}

fn randomized_svd(matrix: DMatrix<f64>) -> Result<(Vec<f64>, DMatrix<f64>), PcaError> {
    let limit = matrix.nrows().min(matrix.ncols());
    let width = (MAX_COMPONENTS + OVERSAMPLING).min(limit);
    if width == limit {
        return thin_svd(matrix);
    }

    let sketch = sketch_values().take(matrix.ncols() * width);
    let omega = DMatrix::from_iterator(matrix.ncols(), width, sketch);
    let mut basis = (&matrix * omega).qr().q();
    for _ in 0..POWER_ITERATIONS {
        let right_basis = matrix.tr_mul(&basis).qr().q();
        basis = (&matrix * right_basis).qr().q();
    }
    let reduced = basis.tr_mul(&matrix);
    let residual_bound = (&matrix - &basis * &reduced).norm();
    let spectrum = thin_svd(reduced)?;
    if rank_is_resolved(&spectrum.0, residual_bound) {
        return Ok(spectrum);
    }
    // Fall back directly to exact thin SVD rather than repeatedly doubling the
    // sketch width, which is slower than exact SVD on full-rank cohorts.
    thin_svd(matrix)
}

fn rank_is_resolved(singular_values: &[f64], residual_bound: f64) -> bool {
    // Since XᵀX = BᵀB + EᵀE, each true sigma lies between the
    // corresponding reduced sigma and hypot(reduced sigma, ||E||_F).
    let rank = numerical_rank(singular_values);
    let leading = singular_values[0];
    let threshold_upper = rank_threshold(leading.hypot(residual_bound));
    let last_retained = rank == 0 || singular_values[rank - 1] > threshold_upper;
    let next = singular_values.get(rank).copied().unwrap_or(0.0);
    last_retained && next.hypot(residual_bound) <= rank_threshold(leading)
}

fn sketch_values() -> impl Iterator<Item = f64> {
    let mut state = SEED;
    std::iter::repeat_with(move || {
        // SplitMix64, with the upper 53 bits mapped to [-1, 1).
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = state;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^= bits >> 31;
        (bits >> 11) as f64 * (1.0 / (1_u64 << 52) as f64) - 1.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LayoutSpaceId, PcaFrame};

    #[test]
    fn rank_threshold_uses_strict_relative_and_absolute_cutoffs() {
        assert_eq!(numerical_rank(&[1.0, 1e-6, 1e-9]), 1);
        assert_eq!(numerical_rank(&[1e-5, 1e-9]), 1);
        assert_eq!(numerical_rank(&[1e-9]), 0);
    }

    #[test]
    fn randomized_svd_resolves_low_rank_from_sketch() {
        let rows = EXACT_COHORT_LIMIT + 1;
        let dim = MAX_COMPONENTS + OVERSAMPLING + 2;
        let mut matrix = DMatrix::zeros(rows, dim);
        matrix[(0, 0)] = 4.0;
        matrix[(1, 1)] = 2.0;
        matrix[(2, 2)] = 1.0;

        let (values, v_t) = decompose(matrix.clone()).unwrap();
        assert_eq!(values.len(), MAX_COMPONENTS + OVERSAMPLING);
        assert_eq!(numerical_rank(&values), 3);
        for (&actual, expected) in values.iter().zip([4.0, 2.0, 1.0]) {
            assert!((actual - expected).abs() < 1e-10);
        }
        assert_eq!(decompose(matrix).unwrap(), (values, v_t));
    }

    #[test]
    fn randomized_fit_falls_back_to_exact_when_rank_exceeds_sketch() {
        let rows = EXACT_COHORT_LIMIT + 1;
        let dim = MAX_COMPONENTS + OVERSAMPLING + 1;
        let mut vectors = vec![vec![0.0; dim]; rows];
        for pc in 0..dim {
            vectors[2 * pc][pc] = 1.0;
            vectors[2 * pc + 1][pc] = -1.0;
        }

        let frame = PcaFrame::fit(
            LayoutSpaceId {
                model_id: "test-space".into(),
                dim,
            },
            &vectors,
        )
        .unwrap();
        assert_eq!(frame.rank, dim);
        assert_eq!(frame.singular_values.len(), MAX_COMPONENTS);
        assert!(frame
            .components
            .iter()
            .all(|row| row.len() == MAX_COMPONENTS));
        for ratio in frame.explained_variance_ratio {
            assert!((ratio - 1.0 / dim as f64).abs() < 1e-10);
        }
    }
}
