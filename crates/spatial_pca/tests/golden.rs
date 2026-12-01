use std::collections::BTreeMap;

use serde::Deserialize;
use spatial_pca::{quantile_type7, LayoutSpaceId, PcaFrame};

const TOLERANCE: f64 = 1e-5;

macro_rules! fixture {
    ($name:ident) => {
        serde_json::from_str(include_str!(concat!(
            "../../../docs/fixtures/v1/pca/",
            stringify!($name),
            ".json"
        )))
        .expect(stringify!($name))
    };
}

#[derive(Deserialize)]
struct FitFixture<T> {
    version: u32,
    layout_space_id: LayoutSpaceId,
    vectors: Vec<Vec<f64>>,
    expected: T,
    #[serde(default)]
    projector_blocks: Vec<[usize; 2]>,
    #[serde(default)]
    selected_axes: Option<[usize; 3]>,
    #[serde(default)]
    out_of_sample: BTreeMap<String, Vec<Vec<f64>>>,
}

#[derive(Deserialize)]
struct FitSummary {
    mean: Vec<f64>,
    rank: usize,
    singular_values: Vec<f64>,
    explained_variance_ratio: Vec<f64>,
}

#[derive(Deserialize)]
struct ExactFit {
    #[serde(flatten)]
    fit: FitSummary,
    components: Vec<Vec<f64>>,
    scale: f64,
    fit_baseline_residual: f64,
    coordinates: Vec<[f64; 3]>,
    #[serde(default)]
    out_of_sample: BTreeMap<String, TransformExpected>,
}

#[derive(Deserialize)]
struct TransformExpected {
    coordinates: Vec<[f64; 3]>,
    selected_coordinates: Vec<[f64; 3]>,
    residual_energy: f64,
    refit_recommended: bool,
}

#[derive(Deserialize)]
struct TiedFit {
    #[serde(flatten)]
    fit: FitSummary,
    projectors: Vec<Vec<Vec<f64>>>,
}

#[derive(Deserialize)]
struct QuantileFixture {
    version: u32,
    probability: f64,
    samples: Vec<Vec<f64>>,
    expected: QuantileExpected,
}

#[derive(Deserialize)]
struct QuantileExpected {
    quantiles: Vec<f64>,
}

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < TOLERANCE,
        "expected {expected}, got {actual}"
    );
}

fn close_values(actual: &[f64], expected: &[f64]) {
    assert_eq!(actual.len(), expected.len());
    for (&actual, &expected) in actual.iter().zip(expected) {
        close(actual, expected);
    }
}

fn close_rows(actual: &[impl AsRef<[f64]>], expected: &[impl AsRef<[f64]>]) {
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.iter().zip(expected) {
        close_values(actual.as_ref(), expected.as_ref());
    }
}

fn fit<T>(fixture: &FitFixture<T>, expected: &FitSummary) -> PcaFrame {
    assert_eq!(fixture.version, 1);
    let frame = PcaFrame::fit(fixture.layout_space_id.clone(), &fixture.vectors).unwrap();
    assert_eq!(frame.layout_space_id, fixture.layout_space_id);
    assert_eq!(frame.rank, expected.rank);
    close_values(&frame.mean, &expected.mean);
    close_values(&frame.singular_values, &expected.singular_values);
    close_values(
        &frame.explained_variance_ratio,
        &expected.explained_variance_ratio,
    );
    frame
}

fn check_exact(fixture: &FitFixture<ExactFit>) -> PcaFrame {
    let expected = &fixture.expected;
    let frame = fit(fixture, &expected.fit);
    close_rows(&frame.components, &expected.components);
    close(frame.scale, expected.scale);
    close(frame.fit_baseline_residual, expected.fit_baseline_residual);
    close(
        frame.residual_energy(&fixture.vectors).unwrap(),
        expected.fit_baseline_residual,
    );
    let coordinates = frame.project_3d(&fixture.vectors).unwrap();
    close_rows(&coordinates, &expected.coordinates);
    for row in coordinates {
        for missing in row.iter().skip(frame.rank) {
            assert_eq!(missing.to_bits(), 0.0_f64.to_bits());
        }
    }
    frame
}

fn check_tied(fixture: &FitFixture<TiedFit>) {
    let frame = fit(fixture, &fixture.expected.fit);
    assert_eq!(
        fixture.projector_blocks.len(),
        fixture.expected.projectors.len()
    );
    for (&[start, stop], expected) in fixture
        .projector_blocks
        .iter()
        .zip(&fixture.expected.projectors)
    {
        let projector: Vec<Vec<f64>> = frame
            .components
            .iter()
            .map(|left| {
                frame
                    .components
                    .iter()
                    .map(|right| (start..stop).map(|pc| left[pc] * right[pc]).sum())
                    .collect()
            })
            .collect();
        close_rows(&projector, expected);
    }

    let coordinates = frame.project_3d(&fixture.vectors).unwrap();
    let radii: Vec<f64> = coordinates
        .iter()
        .map(|row| row.iter().map(|value| value * value).sum::<f64>().sqrt())
        .collect();
    close(quantile_type7(&radii, 0.95).unwrap(), 12.0);

    let saved = serde_json::to_string(&frame).unwrap();
    let restored: PcaFrame = serde_json::from_str(&saved).unwrap();
    assert_eq!(restored, frame);
    assert_eq!(restored.project_3d(&fixture.vectors).unwrap(), coordinates);
}

#[test]
fn full_rank() {
    check_exact(&fixture!(full_rank));
}

#[test]
fn rank_two() {
    check_exact(&fixture!(rank_2));
}

#[test]
fn rank_one() {
    check_exact(&fixture!(rank_1));
}

#[test]
fn identical_vectors() {
    let frame = check_exact(&fixture!(rank_0_identical));
    assert_eq!(frame.scale, 1.0);
}

#[test]
fn internal_tie() {
    check_tied(&fixture!(internal_tie_s2_s3));
}

#[test]
fn cutoff_tie() {
    check_tied(&fixture!(cutoff_tie_s3_s4));
}

#[test]
fn sign_near_tie() {
    let frame = check_exact(&fixture!(sign_near_tie));
    assert!(frame.components[0][0] > 0.0);
    assert!(frame.components[1][0] < 0.0);
    let gap = frame.components[1][0].abs() - frame.components[0][0].abs();
    assert!((0.0..1e-6).contains(&gap) && gap > 0.0);
}

#[test]
fn type7_quantiles() {
    let fixture: QuantileFixture = fixture!(quantile_type7);
    assert_eq!(fixture.version, 1);
    let quantiles: Vec<f64> = fixture
        .samples
        .iter()
        .map(|sample| quantile_type7(sample, fixture.probability).unwrap())
        .collect();
    close_values(&quantiles, &fixture.expected.quantiles);
}

#[test]
fn transform_and_drift() {
    let fixture: FitFixture<ExactFit> = fixture!(transform_and_drift);
    let frame = check_exact(&fixture);
    let axes = fixture.selected_axes.unwrap();

    assert_eq!(
        fixture.out_of_sample.len(),
        fixture.expected.out_of_sample.len()
    );
    for (name, vectors) in &fixture.out_of_sample {
        let expected = &fixture.expected.out_of_sample[name];
        close_rows(&frame.project_3d(vectors).unwrap(), &expected.coordinates);
        close_rows(
            &frame.project_selected_axes(vectors, axes).unwrap(),
            &expected.selected_coordinates,
        );
        for ((vector, coordinates), selected_coordinates) in vectors
            .iter()
            .zip(&expected.coordinates)
            .zip(&expected.selected_coordinates)
        {
            close_values(&frame.transform_3d(vector).unwrap(), coordinates);
            close_values(
                &frame.transform_selected_axes(vector, axes).unwrap(),
                selected_coordinates,
            );
        }
        let residual = frame.residual_energy(vectors).unwrap();
        close(residual, expected.residual_energy);
        assert_eq!(
            frame.refit_recommended(residual),
            expected.refit_recommended
        );
    }

    assert!(!frame.refit_recommended(frame.fit_baseline_residual + 0.15));
}
