//! Build snapshots, retain fitted frames and file identities, and step catalog indexing.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use spatial_api::{CatalogSnapshot, ProjectionPage, ProjectionPoint, ProjectionRequest, StatLine};
use spatial_pca::{LayoutSpaceId, PcaFrame};

use crate::backend::{FileVectors, MediaIndexBackend, SearchHit};
use crate::layout::{self, CUBE_EXTENT};
use crate::panel::{Controls, SearchMode, REFIT_PCA};

const DEFAULT_LIMIT: usize = 10_000;
const QUERY_ID: usize = 0;
const CACHED_FRAMES: usize = 8;
const DEFAULT_BOOTSTRAP_TARGET: usize = 64;
const MAX_INDEX_STEPS: usize = 64;

type ImageIds = Mutex<HashMap<String, usize>>;
type FitCache = CatalogCache<FitKey, Arc<FittedFrame>>;

pub struct Service {
    backend: Box<dyn MediaIndexBackend>,
    frames: Mutex<FitCache>,
    image_ids: Mutex<CatalogCache<Vec<String>, Arc<ImageIds>>>,
    indexing: Mutex<()>,
    bootstrap_target: usize,
    #[cfg(all(test, unix))]
    fits: std::sync::atomic::AtomicUsize,
}

impl Service {
    pub fn new(backend: impl MediaIndexBackend + 'static) -> Self {
        Self {
            backend: Box::new(backend),
            frames: Mutex::new(FitCache::default()),
            image_ids: Mutex::new(CatalogCache::default()),
            indexing: Mutex::new(()),
            bootstrap_target: DEFAULT_BOOTSTRAP_TARGET,
            #[cfg(all(test, unix))]
            fits: 0.into(),
        }
    }

    pub fn projection(&self, body: &ProjectionRequest) -> Result<CatalogSnapshot, String> {
        if body.roots.is_empty() {
            return self.snapshot(body, None);
        }
        let files = self
            .backend
            .vectors(&body.roots)
            .map_err(|error| error.to_string())?;
        if files.vectors.is_empty() {
            return self.snapshot(body, None);
        }
        let roots = catalog_key(&body.roots);
        let fitted = self.frame(
            &roots,
            &files,
            body.activated.as_deref() == Some(REFIT_PCA),
            0,
        )?;
        let ids = self.catalog_ids(&roots)?;
        self.snapshot(
            body,
            Some(CatalogData {
                files: &files,
                fitted: &fitted,
                ids: &ids,
            }),
        )
    }

    pub fn search(
        &self,
        roots: &[String],
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, String> {
        let mut hits = self
            .backend
            .search(roots, query, limit)
            .map_err(|error| error.to_string())?;
        for hit in &mut hits {
            hit.score = hit.normalized_score();
        }
        Ok(hits)
    }

    pub fn catalog(
        &self,
        body: &ProjectionRequest,
        mut emit: impl FnMut(CatalogEvent<'_>) -> bool,
    ) -> Result<(), String> {
        if body.roots.is_empty() {
            let snapshot = self.snapshot(body, None)?;
            emit(CatalogEvent::Snapshot {
                complete: true,
                roots: &body.roots,
                snapshot: &snapshot,
            });
            return Ok(());
        }
        if !emit(CatalogEvent::Progress {
            message: "Checking the media index…",
        }) {
            return Ok(());
        }
        let status = self.backend.status().map_err(|error| error.to_string())?;
        if status.indexing.state == "paused" {
            return Err("media-index indexing is paused.".to_owned());
        }
        let estimate = self
            .backend
            .estimate(&body.roots)
            .map_err(|error| error.to_string())?;
        let roots = catalog_key(&body.roots);
        let mut steps = 1;
        let mut previous_remaining = None;
        let mut failed_paths = BTreeSet::new();
        let mut stream_layout: Option<(Arc<FittedFrame>, Arc<ImageIds>)> = None;
        loop {
            let step = {
                let _indexing = self.indexing.lock().map_err(|error| error.to_string())?;
                self.backend
                    .index_folders(&body.roots, steps)
                    .map_err(|error| error.to_string())?
            };
            if step.state == "paused" {
                return Err("media-index indexing is paused.".to_owned());
            }
            steps = (steps * 2).min(MAX_INDEX_STEPS);
            failed_paths.extend(step.errors.into_keys());
            let files = self
                .backend
                .vectors(&body.roots)
                .map_err(|error| error.to_string())?;
            failed_paths.retain(|path| !files.vectors.contains_key(path));
            let stalled = step.indexed == 0
                && previous_remaining.is_some_and(|remaining| step.remaining >= remaining);
            if stalled && failed_paths.is_empty() {
                return Err("media-index indexing stopped making progress.".to_owned());
            }
            let complete = step.remaining == 0
                || (step.indexed == 0 && step.remaining <= failed_paths.len())
                || stalled;
            previous_remaining = Some(step.remaining);

            let indexed = files.vectors.len();
            let total = if complete {
                indexed
            } else {
                estimate
                    .total_files
                    .max(indexed.saturating_add(step.remaining))
            };
            let message = format!("Indexing {indexed} / {total}");
            let bootstrap = self.bootstrap_target.min(total);
            if stream_layout.is_none() && !complete && (indexed == 0 || indexed < bootstrap) {
                if !emit(CatalogEvent::Progress { message: &message }) {
                    return Ok(());
                }
                continue;
            }
            let mut snapshot = if indexed == 0 {
                self.snapshot(body, None)?
            } else {
                if stream_layout.is_none() {
                    let refit = body.activated.as_deref() == Some(REFIT_PCA);
                    let fitted = self.frame(&roots, &files, refit, bootstrap)?;
                    stream_layout = Some((fitted, self.catalog_ids(&roots)?));
                }
                let (fitted, ids) = stream_layout.as_ref().expect("stream has a fitted layout");
                let space = &fitted.frame.layout_space_id;
                if space.model_id != files.layout_space_id || space.dim != files.dim {
                    return Err("media-index layout space changed during indexing.".to_owned());
                }
                self.snapshot(
                    body,
                    Some(CatalogData {
                        files: &files,
                        fitted,
                        ids,
                    }),
                )?
            };
            snapshot.panel.summary = message;
            snapshot.panel.stats.push(StatLine {
                label: "indexed".to_owned(),
                value: format!("{indexed} / {total}"),
            });
            if !failed_paths.is_empty() {
                snapshot.panel.stats.push(StatLine {
                    label: "failed".to_owned(),
                    value: failed_paths.len().to_string(),
                });
            }
            if complete && indexed > 0 {
                let (fitted, ids) = stream_layout.take().expect("stream has a fitted layout");
                // An active stream can outlive its cache entry.
                self.frames
                    .lock()
                    .map_err(|error| error.to_string())?
                    .get_or_insert_with(FitKey::new(&roots, &files), || fitted);
                self.image_ids
                    .lock()
                    .map_err(|error| error.to_string())?
                    .get_or_insert_with(roots.clone(), || ids);
            }
            if !emit(CatalogEvent::Snapshot {
                complete,
                roots: &body.roots,
                snapshot: &snapshot,
            }) || complete
            {
                return Ok(());
            }
        }
    }

    fn snapshot(
        &self,
        body: &ProjectionRequest,
        catalog: Option<CatalogData<'_>>,
    ) -> Result<CatalogSnapshot, String> {
        let mut projection = ProjectionPage {
            offset: body.offset,
            limit: if body.limit == 0 {
                DEFAULT_LIMIT
            } else {
                body.limit
            },
            ..ProjectionPage::default()
        };
        let panel_v2 = body.has_capability(spatial_api::CAPABILITY_PANEL_V2);
        let want_pole_labels = body.has_capability(spatial_api::CAPABILITY_AXIS_POLE_LABELS);
        let Some(CatalogData { files, fitted, ids }) = catalog else {
            let controls = Controls::from_values(&body.control_values, None);
            return Ok(CatalogSnapshot {
                panel: controls.panel_for_capabilities(None, 0, 0, panel_v2),
                projection,
            });
        };
        let frame = &fitted.frame;
        let controls = Controls::from_values(&body.control_values, Some(frame));

        let query = if controls.search_mode == SearchMode::Place && !controls.query.is_empty() {
            let mut embeddings = layout::embed(
                self.backend.as_ref(),
                files,
                std::slice::from_ref(&controls.query),
            )?;
            embeddings.pop()
        } else {
            None
        };
        let mut coordinates = layout::project(
            self.backend.as_ref(),
            &body.roots,
            files,
            frame,
            &fitted.cohort,
            &controls,
            query.as_deref(),
        )?;
        if !controls.query.is_empty() {
            projection.score_label = Some(match controls.search_mode {
                SearchMode::Place => format!("Similarity to «{}»", controls.query),
                SearchMode::Highlight | SearchMode::Filter => {
                    format!("Matches «{}»", controls.query)
                }
            });
        }

        let selected = self.select(&body.roots, files, &controls)?;
        projection.total = selected.len() + usize::from(query.is_some());
        let mut points = Vec::with_capacity(projection.limit.min(projection.total));
        if let Some((query_vector, mut position)) = query.as_deref().zip(coordinates.query_position)
        {
            coordinates.labels[2] = projection.score_label.clone();
            coordinates.pole_labels[2] = None;
            position[2] = CUBE_EXTENT;
            if projection.offset == 0 {
                points.push(make_point(
                    QUERY_ID,
                    "",
                    "query",
                    position,
                    &coordinates.labels,
                    Some(1.0),
                ));
            }
            for (position, vector) in coordinates.positions.iter_mut().zip(files.vectors.values()) {
                position[2] = CUBE_EXTENT * layout::cosine(vector, query_vector);
            }
        }

        {
            let mut ids = ids.lock().map_err(|error| error.to_string())?;
            for item in selected
                .into_iter()
                .skip(
                    projection
                        .offset
                        .saturating_sub(usize::from(query.is_some())),
                )
                .take(projection.limit - points.len())
            {
                let path = item.path;
                let next_id = ids.len() + 1;
                let image_id = *ids.entry(path.to_owned()).or_insert(next_id);
                let position = coordinates.positions[item.index];
                let score = if query.is_some() {
                    Some(((position[2] / CUBE_EXTENT + 1.0) / 2.0) as f32)
                } else {
                    item.score
                };
                points.push(make_point(
                    image_id,
                    path,
                    media_type(path),
                    position,
                    &coordinates.labels,
                    score,
                ));
            }
        }
        projection.points = points;
        projection.axis_labels = coordinates.labels;
        if want_pole_labels && coordinates.pole_labels.iter().any(Option::is_some) {
            projection.axis_pole_labels = Some(coordinates.pole_labels);
        }

        let mut panel = controls.panel_for_capabilities(
            Some(frame),
            projection.points.len(),
            projection.total,
            panel_v2,
        );
        let vectors: Vec<_> = files.vectors.values().map(Vec::as_slice).collect();
        let residual = frame
            .residual_energy_f32(&vectors)
            .map_err(|error| error.to_string())?;
        if frame.refit_recommended(residual) {
            panel.stats.push(StatLine {
                label: "PCA".to_owned(),
                value: "refit recommended".to_owned(),
            });
        }
        Ok(CatalogSnapshot { panel, projection })
    }

    fn frame(
        &self,
        roots: &[String],
        files: &FileVectors,
        refit: bool,
        minimum_cohort: usize,
    ) -> Result<Arc<FittedFrame>, String> {
        let key = FitKey::new(roots, files);
        if !refit {
            let mut frames = self.frames.lock().map_err(|error| error.to_string())?;
            if let Some(cached) = frames
                .get(&key)
                .filter(|fit| fit.cohort.len() >= minimum_cohort)
            {
                return Ok(cached);
            }
        }

        let vectors: Vec<_> = files.vectors.values().map(Vec::as_slice).collect();
        let frame = PcaFrame::fit_f32(
            LayoutSpaceId {
                model_id: files.layout_space_id.clone(),
                dim: files.dim,
            },
            &vectors,
        )
        .map_err(|error| error.to_string())?;
        let fitted = Arc::new(FittedFrame {
            frame,
            cohort: files.vectors.keys().cloned().collect(),
        });
        #[cfg(all(test, unix))]
        self.fits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let mut frames = self.frames.lock().map_err(|error| error.to_string())?;
        if !refit {
            if let Some(cached) = frames
                .get(&key)
                .filter(|fit| fit.cohort.len() >= minimum_cohort)
            {
                return Ok(cached);
            }
        }
        frames.insert(key, Arc::clone(&fitted));
        Ok(fitted)
    }

    fn catalog_ids(&self, roots: &[String]) -> Result<Arc<ImageIds>, String> {
        let mut catalogs = self.image_ids.lock().map_err(|error| error.to_string())?;
        Ok(catalogs.get_or_insert_with(roots.to_owned(), Arc::default))
    }

    fn select<'a>(
        &self,
        roots: &[String],
        files: &'a FileVectors,
        controls: &Controls,
    ) -> Result<Vec<Selected<'a>>, String> {
        let all = files
            .vectors
            .keys()
            .enumerate()
            .map(|(index, path)| Selected {
                index,
                path,
                score: None,
            });
        if controls.query.is_empty() || controls.search_mode == SearchMode::Place {
            return Ok(all.collect());
        }

        let by_path: HashMap<_, _> = files
            .vectors
            .keys()
            .enumerate()
            .map(|(index, path)| (path.as_str(), index))
            .collect();
        let hits = self.search(roots, &controls.query, controls.top_k)?;
        let mut seen = HashSet::new();
        let matches: Vec<_> = hits
            .iter()
            .take(controls.top_k)
            .filter_map(|hit| {
                let (&path, &index) = by_path.get_key_value(hit.path.as_str())?;
                seen.insert(path).then_some(Selected {
                    index,
                    path,
                    score: Some(hit.score as f32),
                })
            })
            .collect();

        if controls.search_mode == SearchMode::Filter {
            return Ok(matches);
        }
        let scores: HashMap<_, _> = matches
            .into_iter()
            .map(|item| (item.index, item.score))
            .collect();
        Ok(all
            .map(|mut item| {
                item.score = scores.get(&item.index).copied().flatten();
                item
            })
            .collect())
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogEvent<'a> {
    Progress {
        message: &'a str,
    },
    Snapshot {
        complete: bool,
        roots: &'a [String],
        #[serde(flatten)]
        snapshot: &'a CatalogSnapshot,
    },
    Error {
        message: &'a str,
    },
}

struct Selected<'a> {
    index: usize,
    path: &'a str,
    score: Option<f32>,
}

fn make_point(
    image_id: usize,
    path: &str,
    media_type: &str,
    position: [f64; 3],
    labels: &[Option<String>; 3],
    score: Option<f32>,
) -> ProjectionPoint {
    ProjectionPoint {
        image_id,
        point_key: None,
        path: path.to_owned(),
        position: position.map(|value| value as f32),
        group: None,
        width: None,
        height: None,
        media_type: media_type.to_owned(),
        duration_seconds: None,
        coordinate_labels: std::array::from_fn(|axis| {
            labels[axis].as_ref().map(|_| {
                let value = position[axis];
                format!("{:.2}", if value.abs() < 0.005 { 0.0 } else { value })
            })
        }),
        web: None,
        score,
        status: Default::default(),
        mutable_position: false,
        media_rev: 0,
        caps: Vec::new(),
        face_label: None,
    }
}

fn media_type(path: &str) -> &'static str {
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str());
    if extension.is_some_and(|extension| {
        ["mp4", "webm", "mov", "mkv", "m4v", "avi"]
            .iter()
            .any(|video| extension.eq_ignore_ascii_case(video))
    }) {
        "video"
    } else {
        "image"
    }
}

struct CatalogData<'a> {
    files: &'a FileVectors,
    fitted: &'a FittedFrame,
    ids: &'a ImageIds,
}

struct FittedFrame {
    frame: PcaFrame,
    cohort: HashSet<String>,
}

#[derive(PartialEq, Eq)]
struct FitKey {
    roots: Vec<String>,
    layout_space_id: String,
    dim: usize,
}

impl FitKey {
    fn new(roots: &[String], files: &FileVectors) -> Self {
        Self {
            roots: roots.to_owned(),
            layout_space_id: files.layout_space_id.clone(),
            dim: files.dim,
        }
    }
}

fn catalog_key(roots: &[String]) -> Vec<String> {
    let mut roots = roots.to_vec();
    roots.sort_unstable();
    roots.dedup();
    roots
}

struct CatalogCache<K, V> {
    entries: VecDeque<(K, V)>,
}

impl<K, V> Default for CatalogCache<K, V> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }
}

impl<K: Eq, V: Clone> CatalogCache<K, V> {
    fn get(&mut self, key: &K) -> Option<V> {
        let index = self.entries.iter().position(|(cached, _)| cached == key)?;
        let entry = self
            .entries
            .remove(index)
            .expect("located cache entry is present");
        let value = entry.1.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    fn insert(&mut self, key: K, value: V) {
        if let Some(index) = self.entries.iter().position(|(cached, _)| *cached == key) {
            self.entries.remove(index);
        } else if self.entries.len() == CACHED_FRAMES {
            self.entries.pop_front();
        }
        self.entries.push_back((key, value));
    }

    fn get_or_insert_with(&mut self, key: K, create: impl FnOnce() -> V) -> V {
        if let Some(cached) = self.get(&key) {
            return cached;
        }
        let value = create();
        self.insert(key, value.clone());
        value
    }
}

#[cfg(all(test, unix))]
impl Service {
    pub fn with_bootstrap_target(mut self, target: usize) -> Self {
        self.bootstrap_target = target;
        self
    }

    pub fn fit_count(&self) -> usize {
        self.fits.load(std::sync::atomic::Ordering::Relaxed)
    }
}
