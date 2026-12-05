//! Project file vectors and an optional search marker into the active axes.

use std::collections::HashSet;

use spatial_pca::PcaFrame;

use crate::backend::{FileVectors, MediaIndexBackend};
use crate::panel::{pc_label, Axis, Controls, Layout};

pub const CUBE_EXTENT: f64 = 12.0;

pub struct Coordinates {
    pub labels: [Option<String>; 3],
    pub pole_labels: [Option<[String; 2]>; 3],
    pub positions: Vec<[f64; 3]>,
    pub query_position: Option<[f64; 3]>,
}

pub fn project(
    backend: &dyn MediaIndexBackend,
    roots: &[String],
    files: &FileVectors,
    frame: &PcaFrame,
    fit_cohort: &HashSet<String>,
    controls: &Controls,
    query: Option<&[f32]>,
) -> Result<Coordinates, String> {
    let vectors: Vec<_> = files.vectors.values().map(Vec::as_slice).collect();
    let query_wide = query.map(|vector| vector.iter().copied().map(f64::from).collect::<Vec<_>>());
    let mut labels = std::array::from_fn(|index| axis_label(&controls.axes[index], frame));
    let mut pole_labels = std::array::from_fn(|index| axis_pole_label(&controls.axes[index]));
    if controls.layout == Layout::Pca3d {
        return Ok(Coordinates {
            labels,
            pole_labels,
            positions: frame
                .project_3d_f32(&vectors)
                .map_err(|error| error.to_string())?,
            query_position: query_wide
                .as_deref()
                .map(|vector| frame.transform_3d(vector))
                .transpose()
                .map_err(|error| error.to_string())?,
        });
    }

    // Place uses the layout's X and Y axes. Its Z axis is computed from the
    // query directly, so a text prompt on the layout's Z axis needs no scoring.
    let axes = if query.is_some() {
        &controls.axes[..2]
    } else {
        &controls.axes
    };
    let pc_indices = std::array::from_fn(|index| match axes.get(index) {
        Some(Axis::Pc(Some(pc))) => *pc,
        _ => 0,
    });
    let has_pcs = axes.iter().any(|axis| matches!(axis, Axis::Pc(Some(_))));
    let (mut positions, mut query_position) = if has_pcs {
        let positions = frame
            .project_selected_axes_f32(&vectors, pc_indices)
            .map_err(|error| error.to_string())?;
        let query_position = query_wide
            .as_deref()
            .map(|vector| frame.transform_selected_axes(vector, pc_indices))
            .transpose()
            .map_err(|error| error.to_string())?;
        (positions, query_position)
    } else {
        (vec![[0.0; 3]; vectors.len()], query.map(|_| [0.0; 3]))
    };

    let text = TextPlan::new(axes);
    if !text.prompts.is_empty() {
        let scores = text.score(backend, roots, files, query)?;
        for (position, scores) in positions.iter_mut().zip(scores.files) {
            for (axis, prompts) in text.axes.iter().enumerate() {
                if let Some(prompts) = prompts {
                    position[axis] = prompts.difference(&scores);
                }
            }
        }
        if let Some((position, scores)) = query_position.as_mut().zip(scores.query.as_ref()) {
            for (axis, prompts) in text.axes.iter().enumerate() {
                if let Some(prompts) = prompts {
                    position[axis] = prompts.difference(scores);
                }
            }
        }
    }

    // New files must not change the scale established by the fit cohort.
    let in_cohort: Vec<_> = files
        .vectors
        .keys()
        .map(|path| fit_cohort.contains(path))
        .collect();
    for (axis, source) in axes.iter().enumerate() {
        if matches!(source, Axis::Pc(None)) || labels[axis].is_none() {
            for position in &mut positions {
                position[axis] = 0.0;
            }
            if let Some(position) = &mut query_position {
                position[axis] = 0.0;
            }
            labels[axis] = None;
            pole_labels[axis] = None;
            continue;
        }
        let extent = positions
            .iter()
            .zip(&in_cohort)
            .filter(|(_, member)| **member)
            .map(|(position, _)| position[axis].abs())
            .fold(0.0, f64::max);
        if extent > 0.0 {
            for position in &mut positions {
                position[axis] = CUBE_EXTENT * (position[axis] / extent);
            }
            if let Some(position) = &mut query_position {
                position[axis] = CUBE_EXTENT * (position[axis] / extent);
            }
        }
    }

    Ok(Coordinates {
        labels,
        pole_labels,
        positions,
        query_position,
    })
}

fn axis_pole_label(axis: &Axis) -> Option<[String; 2]> {
    match axis {
        Axis::Text { negative, positive } if !negative.is_empty() || !positive.is_empty() => {
            Some([negative.clone(), positive.clone()])
        }
        _ => None,
    }
}

fn axis_label(axis: &Axis, frame: &PcaFrame) -> Option<String> {
    match axis {
        Axis::Pc(index) => {
            index.map(|index| pc_label(index, frame.explained_variance_ratio[index]))
        }
        Axis::Text { negative, positive } => match (negative.is_empty(), positive.is_empty()) {
            (false, false) => Some(format!("{negative} ↔ {positive}")),
            (true, false) => Some(positive.clone()),
            (false, true) => Some(format!("not {negative}")),
            (true, true) => None,
        },
    }
}

struct Prompts {
    negative: Option<usize>,
    positive: Option<usize>,
}

impl Prompts {
    fn difference(&self, scores: &[f64]) -> f64 {
        self.positive.map_or(0.0, |index| scores[index])
            - self.negative.map_or(0.0, |index| scores[index])
    }
}

struct TextPlan {
    axes: Vec<Option<Prompts>>,
    prompts: Vec<String>,
}

struct PromptScores {
    files: Vec<Vec<f64>>,
    query: Option<Vec<f64>>,
}

impl TextPlan {
    fn new(axes: &[Axis]) -> Self {
        let mut prompts = Vec::new();
        let mut add = |prompt: &str| {
            if prompt.is_empty() {
                return None;
            }
            Some(
                prompts
                    .iter()
                    .position(|existing| existing == prompt)
                    .unwrap_or_else(|| {
                        prompts.push(prompt.to_owned());
                        prompts.len() - 1
                    }),
            )
        };
        let axes = axes
            .iter()
            .map(|axis| match axis {
                Axis::Pc(_) => None,
                Axis::Text { negative, positive } => Some(Prompts {
                    negative: add(negative),
                    positive: add(positive),
                }),
            })
            .collect();
        Self { axes, prompts }
    }

    fn score(
        &self,
        backend: &dyn MediaIndexBackend,
        roots: &[String],
        files: &FileVectors,
        query: Option<&[f32]>,
    ) -> Result<PromptScores, String> {
        let native = match backend.score_texts(roots, &self.prompts) {
            Ok(scores) => {
                validate_space(files, &scores.layout_space_id, scores.dim)?;
                (query.is_none() || scores.scoring_mode == "cosine").then_some(scores.scores)
            }
            Err(error) if error.unsupported() => None,
            Err(error) => return Err(error.to_string()),
        };
        if let Some(mut scores) = native {
            let file_scores = files
                .vectors
                .keys()
                .map(|path| {
                    scores
                        .remove(path)
                        .filter(|row| {
                            row.len() == self.prompts.len()
                                && row.iter().all(|score| score.is_finite())
                        })
                        .ok_or_else(|| {
                            format!(
                                "media-index returned missing or invalid text scores for {path}."
                            )
                        })
                })
                .collect::<Result<_, _>>()?;
            let query_scores = query
                .map(|vector| {
                    let embeddings = embed(backend, files, &self.prompts)?;
                    Ok::<_, String>(
                        compare(vector, &embeddings)
                            .into_iter()
                            .map(|value| (value + 1.0) / 2.0)
                            .collect(),
                    )
                })
                .transpose()?;
            return Ok(PromptScores {
                files: file_scores,
                query: query_scores,
            });
        }

        // A placed query has one embedding, so file scores must use the
        // same cosine basis when native scoring uses a different metric.
        let embeddings = embed(backend, files, &self.prompts)?;
        Ok(PromptScores {
            files: files
                .vectors
                .values()
                .map(|vector| compare(vector, &embeddings))
                .collect(),
            query: query.map(|vector| compare(vector, &embeddings)),
        })
    }
}

fn compare(vector: &[f32], embeddings: &[Vec<f32>]) -> Vec<f64> {
    embeddings
        .iter()
        .map(|embedding| cosine(vector, embedding))
        .collect()
}

pub fn embed(
    backend: &dyn MediaIndexBackend,
    files: &FileVectors,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, String> {
    let response = backend
        .embed_text(texts)
        .map_err(|error| error.to_string())?;
    validate_space(files, &response.layout_space_id, response.dim)?;
    if response.vectors.len() != texts.len()
        || response.vectors.iter().any(|vector| {
            vector.len() != files.dim || vector.iter().any(|value| !value.is_finite())
        })
    {
        return Err("media-index returned missing or invalid text vectors.".to_owned());
    }
    Ok(response.vectors)
}

fn validate_space(files: &FileVectors, layout_space_id: &str, dim: usize) -> Result<(), String> {
    if files.layout_space_id == layout_space_id && files.dim == dim {
        Ok(())
    } else {
        Err("media-index text and file vectors use different layout spaces.".to_owned())
    }
}

pub fn cosine(left: &[f32], right: &[f32]) -> f64 {
    let (mut dot, mut left_norm, mut right_norm) = (0.0, 0.0, 0.0);
    for (&left, &right) in left.iter().zip(right) {
        let (left, right) = (f64::from(left), f64::from(right));
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        return 0.0;
    }
    (dot / (left_norm * right_norm).sqrt()).clamp(-1.0, 1.0)
}
