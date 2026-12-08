use std::collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use spatial_pca::{LayoutSpaceId, PcaFrame};
use spatial_plugin_protocol::{
    LayoutPointOutput, LayoutProjectParams, LayoutProjectResult, ScoreAxisPolicy,
};
use spatial_sdk::api::{PanelLayoutHint, ProjectionPoint, StatLine};
use spatial_sdk::{AttachmentMap, CancelToken, LayoutHandler, PluginContext, Result};

use crate::panel::{Axis, Controls, Mode, SearchMode};
use crate::store::{distinct_space, lock_cancellable, similarity, Space, Vector};
use crate::{Embeddings, Runtime};

const CUBE_EXTENT: f64 = 12.0;
const DEFAULT_LIMIT: usize = 1024;

type Cohort = Vec<(u64, Arc<Vector>)>;

#[derive(Default)]
pub(crate) struct LayoutState {
    epoch: u64,
    primary_space: Option<Space>,
    fits: BTreeMap<Space, Arc<Fitted>>,
}

struct Fitted {
    frame: PcaFrame,
    cohort: Vec<Arc<Vector>>,
}

impl LayoutHandler for Embeddings {
    fn project(
        &self,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: LayoutProjectParams,
        _attachments: AttachmentMap,
    ) -> Result<LayoutProjectResult> {
        anyhow::ensure!(params.layout_id == "embeddings", "Unknown layout");
        project(&self.runtime(), ctx, cancel, params)
    }
}

fn project(
    runtime: &Runtime,
    ctx: &PluginContext,
    cancel: &CancelToken,
    params: LayoutProjectParams,
) -> Result<LayoutProjectResult> {
    let request = runtime.layout_request.fetch_add(1, Ordering::Relaxed) + 1;
    let mut unmapped = BTreeMap::new();
    let mut groups = BTreeMap::<Space, Cohort>::new();
    {
        let store = runtime.store.lock().unwrap();
        for id in &params.item_ids {
            let item = store.items.get(id);
            if let Some(vector) = item.and_then(|item| item.vector.as_ref()) {
                groups
                    .entry(vector.space.clone())
                    .or_default()
                    .push((*id, Arc::clone(vector)));
            } else {
                #[cfg(unix)]
                let absent = "Waiting for an embedding";
                #[cfg(not(unix))]
                let absent = crate::enricher::UNIX_ONLY;
                unmapped.insert(*id, item.map_or(absent, |item| item.reason()).to_owned());
            }
        }
    }
    for group in groups.values_mut() {
        group.sort_unstable_by_key(|(id, _)| *id);
    }

    let provisional = Controls::read(&params.control_values, None);
    let place = provisional.search_mode == SearchMode::Place && !provisional.query.is_empty();
    let texts = provisional.text_prompts(&params.control_values, place);
    let query_token = runtime.layout_query.lock().unwrap().begin(request, &texts);
    let mut embeddings = BTreeMap::new();
    let mut text_error = None;
    if !texts.is_empty() {
        match text_embeddings(runtime, ctx, cancel, &query_token, &texts) {
            Ok(vectors) => embeddings.extend(texts.into_iter().zip(vectors)),
            Err(error) => {
                cancel.check()?;
                query_token.check()?;
                text_error = Some(format!("{error:#}"));
            }
        }
    }
    let refit = matches!(params.activated.as_deref(), Some("refit" | "refit_pca"));
    let text_space = embeddings.values().next().map(|vector| &vector.space);
    let (selected_space, fit, epoch) = {
        let mut layout = lock_cancellable(&runtime.layout, || {
            cancel.check()?;
            query_token.check()
        })?;
        layout.select(&groups, text_space, refit, cancel, &query_token)?
    };
    let frame = fit.as_ref().map(|fit| &fit.frame);
    let controls = Controls::read(&params.control_values, frame);
    let mut result = LayoutProjectResult {
        frame_id: frame_id(epoch, &controls, &params.control_values),
        score_axis: ScoreAxisPolicy::ZOverride,
        layout_hint: PanelLayoutHint::Wide,
        error: controls.error.clone(),
        ..LayoutProjectResult::default()
    };
    if let Some(error) = text_error {
        result.stats.push(StatLine {
            label: "Text embeddings".into(),
            value: error,
        });
    }
    let mut cohort = Vec::new();
    for (space, items) in groups {
        if Some(&space) == selected_space.as_ref() {
            cohort = items;
        } else {
            unmapped.extend(
                items
                    .into_iter()
                    .map(|(id, _)| (id, distinct_space(&space))),
            );
        }
    }
    let lookup = |text: &str| embeddings.get(text).map(Arc::as_ref);
    let query =
        lookup(&controls.query).filter(|query| Some(&query.space) == selected_space.as_ref());
    let axes = ProjectionAxes::new(&controls, frame, &lookup, place && query.is_some());

    let mut matches = Vec::new();
    if let Some(query) = query {
        matches = rank_matches(&cohort, query, controls.threshold, || {
            cancel.check()?;
            query_token.check()
        })?;
        matches.truncate(controls.top_k);
    }

    let selected = if query.is_some() && controls.search_mode == SearchMode::Filter {
        let matched: BTreeSet<_> = matches.iter().map(|&(index, _)| index).collect();
        for (index, (id, vector)) in cohort.iter().enumerate() {
            if !matched.contains(&index) {
                let below = query
                    .and_then(|query| vector.cosine(query))
                    .is_some_and(|cosine| similarity(cosine) < controls.threshold);
                unmapped.insert(
                    *id,
                    if below {
                        "Below similarity threshold"
                    } else {
                        "Outside top matches"
                    }
                    .into(),
                );
            }
        }
        matches.iter().map(|&(index, _)| index).collect()
    } else {
        (0..cohort.len()).collect::<Vec<_>>()
    };

    let extent = if let Some(fit) = &fit {
        if controls.mode == Mode::Pca {
            [0.0; 3]
        } else {
            axes.fit_extents(&fit.cohort, cancel)?
        }
    } else {
        [0.0; 3]
    };
    let displayed_query = query.filter(|_| place);
    let mut labels = axes.labels.clone();
    let mut poles = axes.poles.clone();
    if displayed_query.is_some() {
        labels[2] = Some(format!("Similarity to «{}»", controls.query));
        poles[2] = None;
    }

    let limit = if params.limit == 0 {
        DEFAULT_LIMIT
    } else {
        params.limit
    };
    if let Some(query) = displayed_query.filter(|_| params.offset == 0) {
        let mut position = axes.position(query, extent)?;
        position[2] = CUBE_EXTENT * controls.scale;
        result.synthetic_points.push(marker(position, &labels));
    }

    let total = selected.len() + usize::from(displayed_query.is_some());
    let mut points = Vec::new();
    for index in selected
        .into_iter()
        .skip(
            params
                .offset
                .saturating_sub(usize::from(displayed_query.is_some())),
        )
        .take(limit.saturating_sub(result.synthetic_points.len()))
    {
        cancel.check()?;
        query_token.check()?;
        let (id, vector) = &cohort[index];
        let mut position = axes.position(vector, extent)?;
        if let Some(cosine) = displayed_query.and_then(|query| vector.cosine(query)) {
            position[2] = CUBE_EXTENT * controls.scale * f64::from(cosine);
        }
        points.push(LayoutPointOutput {
            item_id: *id,
            position: position.map(|coord| coord as f32),
            group: None,
            coordinate_labels: coordinate_labels(position, &labels),
            mutable_position: true,
        });
    }

    let shown = points.len() + result.synthetic_points.len();
    result.summary = format!("{}  {shown} pts", controls.label());
    result.stats.push(StatLine {
        label: "shown".into(),
        value: format!("{shown} / {total}"),
    });
    result.sections = controls.sections(frame, matches.len());
    result.points = points;
    result.axis_labels = labels;
    result.axis_pole_labels = poles.iter().any(Option::is_some).then_some(poles);
    result.unmapped_reasons = unmapped;
    Ok(result)
}

fn text_embeddings(
    runtime: &Runtime,
    ctx: &PluginContext,
    cancel: &CancelToken,
    query: &CancelToken,
    texts: &[String],
) -> Result<Vec<Arc<Vector>>> {
    #[cfg(unix)]
    {
        runtime.daemon.text(
            ctx,
            &crate::client::Scope {
                cancel,
                superseded: Some(query),
            },
            texts,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (runtime, ctx, cancel, query, texts);
        anyhow::bail!(crate::enricher::UNIX_ONLY);
    }
}

type SelectedFrame = (Option<Space>, Option<Arc<Fitted>>, u64);

impl LayoutState {
    fn select(
        &mut self,
        groups: &BTreeMap<Space, Cohort>,
        text_space: Option<&Space>,
        refit: bool,
        cancel: &CancelToken,
        query: &CancelToken,
    ) -> Result<SelectedFrame> {
        let largest = || {
            groups
                .iter()
                .max_by(|(space, cohort), (other, other_cohort)| {
                    cohort
                        .len()
                        .cmp(&other_cohort.len())
                        .then_with(|| other.cmp(space))
                })
                .map(|(space, _)| space.clone())
        };
        let default = if self.primary_space.is_none() || (refit && text_space.is_none()) {
            largest().or_else(|| self.primary_space.clone())
        } else {
            self.primary_space.clone()
        };
        let selected = text_space.cloned().or_else(|| default.clone());
        let Some(space) = &selected else {
            return Ok((None, None, self.epoch));
        };
        if let Some(cohort) = groups.get(space) {
            if refit || (!self.fits.contains_key(space) && cohort.len() >= 2) {
                let fitted = Fitted::fit(space, cohort)?;
                cancel.check()?;
                query.check()?;
                self.fits.insert(space.clone(), Arc::new(fitted));
                if refit {
                    self.epoch += 1;
                }
            }
        }
        self.primary_space = default;
        Ok((selected.clone(), self.fits.get(space).cloned(), self.epoch))
    }
}

impl Fitted {
    fn fit(space: &Space, items: &Cohort) -> Result<Self> {
        let vectors: Vec<_> = items
            .iter()
            .map(|(_, vector)| vector.values.as_slice())
            .collect();
        let frame = PcaFrame::fit_f32(
            LayoutSpaceId {
                model_id: space.id.clone(),
                dim: space.dim,
            },
            &vectors,
        )?;
        let cohort = items.iter().map(|(_, vector)| Arc::clone(vector)).collect();
        Ok(Self { frame, cohort })
    }
}

fn frame_id(epoch: u64, controls: &Controls, values: &spatial_sdk::api::ControlValues) -> String {
    let mut hash = DefaultHasher::new();
    controls.mode.hash(&mut hash);
    controls.projection_values(values).hash(&mut hash);
    format!("embeddings-{epoch}-{:016x}", hash.finish())
}

struct ProjectionAxes<'a> {
    mode: Mode,
    frame: Option<&'a PcaFrame>,
    source: [ProjectionAxis<'a>; 3],
    labels: [Option<String>; 3],
    poles: [Option<[String; 2]>; 3],
    scale: f64,
}

#[derive(Clone, Copy)]
enum ProjectionAxis<'a> {
    Pc(usize),
    Text {
        negative: Option<&'a Vector>,
        positive: Option<&'a Vector>,
    },
    Unset,
}

impl<'a> ProjectionAxes<'a> {
    fn new(
        controls: &Controls,
        frame: Option<&'a PcaFrame>,
        lookup: &impl Fn(&str) -> Option<&'a Vector>,
        place: bool,
    ) -> Self {
        let mut labels = [None, None, None];
        let mut poles = [None, None, None];
        let source = std::array::from_fn(|index| {
            if place && index == 2 {
                return ProjectionAxis::Unset;
            }
            match &controls.axes[index] {
                Axis::Pc(Some(pc)) => {
                    let ratio = frame.unwrap().explained_variance_ratio[*pc];
                    labels[index] = Some(format!("PC{} ({:.1}%)", pc + 1, ratio * 100.0));
                    ProjectionAxis::Pc(*pc)
                }
                Axis::Text { negative, positive }
                    if !negative.is_empty() || !positive.is_empty() =>
                {
                    labels[index] = Some(match (negative.is_empty(), positive.is_empty()) {
                        (false, false) => format!("{negative} ↔ {positive}"),
                        (true, false) => positive.clone(),
                        (false, true) => format!("not {negative}"),
                        (true, true) => unreachable!(),
                    });
                    poles[index] = Some([negative.clone(), positive.clone()]);
                    ProjectionAxis::Text {
                        negative: lookup(negative),
                        positive: lookup(positive),
                    }
                }
                _ => ProjectionAxis::Unset,
            }
        });
        Self {
            mode: controls.mode,
            frame,
            source,
            labels,
            poles,
            scale: controls.scale,
        }
    }

    fn raw(&self, vector: &Vector) -> Result<[f64; 3]> {
        let mut position = [0.0; 3];
        if let Some(frame) = self.frame.filter(|_| {
            self.source
                .iter()
                .any(|source| matches!(source, ProjectionAxis::Pc(_)))
        }) {
            let values = vector
                .values
                .iter()
                .map(|&value| f64::from(value))
                .collect::<Vec<_>>();
            position = if self.mode == Mode::Pca {
                frame.transform_3d(&values)?
            } else {
                let indices = self.source.map(|source| match source {
                    ProjectionAxis::Pc(index) => index,
                    _ => 0,
                });
                frame.transform_selected_axes(&values, indices)?
            };
        }
        for (coordinate, source) in position.iter_mut().zip(self.source) {
            match source {
                ProjectionAxis::Pc(_) => {}
                ProjectionAxis::Text { negative, positive } => {
                    let score = |text: Option<&Vector>| {
                        text.and_then(|text| vector.cosine(text)).unwrap_or(0.0)
                    };
                    *coordinate = f64::from(score(positive) - score(negative));
                }
                ProjectionAxis::Unset => *coordinate = 0.0,
            }
        }
        Ok(position)
    }

    fn position(&self, vector: &Vector, extent: [f64; 3]) -> Result<[f64; 3]> {
        let mut position = self.raw(vector)?;
        for (coordinate, extent) in position.iter_mut().zip(extent) {
            if extent > 0.0 {
                *coordinate = CUBE_EXTENT * (*coordinate / extent);
            }
            *coordinate *= self.scale;
        }
        Ok(position)
    }

    fn fit_extents(&self, cohort: &[Arc<Vector>], cancel: &CancelToken) -> Result<[f64; 3]> {
        let mut extent = [0.0_f64; 3];
        for vector in cohort {
            cancel.check()?;
            let raw = self.raw(vector)?;
            for (extent, coordinate) in extent.iter_mut().zip(raw) {
                *extent = extent.max(coordinate.abs());
            }
        }
        Ok(extent)
    }
}

fn rank_matches(
    cohort: &Cohort,
    query: &Vector,
    threshold: f32,
    check: impl Fn() -> Result<()>,
) -> Result<Vec<(usize, f32)>> {
    let mut matches = Vec::new();
    for (index, (_, vector)) in cohort.iter().enumerate() {
        if index % 64 == 0 {
            check()?;
        }
        if let Some(score) = vector
            .cosine(query)
            .map(similarity)
            .filter(|score| *score >= threshold)
        {
            matches.push((index, score));
        }
    }
    matches.sort_unstable_by(|(ia, a), (ib, b)| {
        b.total_cmp(a)
            .then_with(|| cohort[*ia].0.cmp(&cohort[*ib].0))
    });
    check()?;
    Ok(matches)
}

fn coordinate_labels(position: [f64; 3], labels: &[Option<String>; 3]) -> [Option<String>; 3] {
    std::array::from_fn(|axis| {
        labels[axis].as_ref().map(|_| {
            let value = position[axis];
            format!("{:.2}", if value.abs() < 0.005 { 0.0 } else { value })
        })
    })
}

fn marker(position: [f64; 3], labels: &[Option<String>; 3]) -> ProjectionPoint {
    ProjectionPoint {
        image_id: 0,
        point_key: Some("__embeddings_query".into()),
        path: String::new(),
        position: position.map(|coordinate| coordinate as f32),
        group: None,
        width: None,
        height: None,
        media_type: "query".into(),
        duration_seconds: None,
        coordinate_labels: coordinate_labels(position, labels),
        web: None,
        score: Some(1.0),
        status: Default::default(),
        mutable_position: true,
        media_rev: 0,
        primary_rev: 0,
        caps: Vec::new(),
        face_path: None,
        face_label: None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn ranks_10k_text_matches_at_1152_dimensions() {
        const DIM: usize = 1152;
        const COUNT: usize = 10_000;
        let space = Space {
            id: "mock".into(),
            dim: DIM,
        };
        let query_values: Vec<f32> = (0..DIM).map(|column| (column % 7 + 1) as f32).collect();
        let query = Vector::normalized(space.clone(), query_values.clone(), None).unwrap();
        let cohort = (0..COUNT)
            .map(|index| {
                let values = if index == 123 {
                    query_values.clone()
                } else {
                    (0..DIM)
                        .map(|column| ((index * 101 + column * 13) % 31) as f32 - 15.0)
                        .collect()
                };
                (
                    index as u64,
                    Arc::new(Vector::normalized(space.clone(), values, None).unwrap()),
                )
            })
            .collect();
        let start = Instant::now();
        let matches = rank_matches(&cohort, &query, 0.0, || Ok(())).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(matches.len(), COUNT);
        assert_eq!(matches[0].0, 123);
        assert!((matches[0].1 - 1.0).abs() < 1e-6);
        assert!(matches.windows(2).all(|pair| pair[0].1 >= pair[1].1));
        println!(
            "10,000 × 1,152 cosine scores and ranking: {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(elapsed < Duration::from_secs(1));
    }
}
