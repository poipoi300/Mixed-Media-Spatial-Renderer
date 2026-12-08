use spatial_plugin_protocol::{EnrichBatchParams, EnrichBatchResult, EnricherItemState};
use spatial_sdk::{
    item_result, CancelToken, EnrichItemOutputExt, EnricherHandler, PluginContext, Result,
};

use crate::Embeddings;

#[cfg(any(not(unix), test))]
pub(crate) const UNIX_ONLY: &str = "media-index is Unix-only";

#[cfg(any(not(unix), test))]
fn unix_only() -> EnricherItemState {
    EnricherItemState::NotApplicable {
        reason: UNIX_ONLY.to_owned(),
    }
}

impl EnricherHandler for Embeddings {
    fn enrich(
        &self,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: EnrichBatchParams,
    ) -> Result<EnrichBatchResult> {
        anyhow::ensure!(params.enricher_id == "embeddings", "Unknown enricher");
        #[cfg(unix)]
        let results = unix::enrich(&self.runtime(), ctx, cancel, params)?;
        #[cfg(not(unix))]
        let results = {
            let _ = ctx;
            cancel.check()?;
            params
                .items
                .iter()
                .map(|item| item_result(item).with_state(unix_only()))
                .collect()
        };
        Ok(EnrichBatchResult {
            results,
            ..EnrichBatchResult::default()
        })
    }
}

#[cfg(unix)]
pub(crate) use unix::BulkState;

#[cfg(unix)]
mod unix {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};

    use anyhow::{bail, Context};
    use sha2::{Digest, Sha256};
    use spatial_plugin_protocol::{
        ContentStamp, EnrichBatchItem, EnrichItemOutput, RepresentationAccess, RepresentationRole,
    };

    use super::*;
    use crate::client::{RemoteError, RootPending, Row, Rows, Scope, Unavailable, Wire};
    use crate::store::{distinct_space, lock_cancellable, similarity, StoredItem, Vector};
    use crate::{panel, Runtime};

    pub(super) fn enrich(
        runtime: &Runtime,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: EnrichBatchParams,
    ) -> Result<Vec<EnrichItemOutput>> {
        let scope = Scope {
            cancel,
            superseded: None,
        };
        let query = panel::query(&params.control_values);
        let texts: Vec<_> = (!query.is_empty()).then_some(query).into_iter().collect();
        let query_token = runtime
            .enrich_query
            .lock()
            .unwrap()
            .begin(params.request_id, &texts);
        let query_scope = Scope {
            cancel,
            superseded: Some(&query_token),
        };
        register(runtime, &params);

        let query = if texts.is_empty() {
            Ok(None)
        } else {
            runtime
                .daemon
                .text(ctx, &query_scope, &texts)
                .map(|mut vectors| vectors.pop())
        };
        query_scope.check()?;

        let mut results = vec![Outcome::pending(); params.items.len()];
        let inputs: Vec<_> = params
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let RepresentationAccess::FilePath { path } = &item.repr.access else {
                    results[index] =
                        Outcome::not_applicable("Embedding requires a local file path");
                    return None;
                };
                Some(Input::new(index, item, path))
            })
            .collect();

        if !inputs.is_empty() {
            let result = collect(runtime, ctx, &scope, &params, &inputs, &mut results);
            scope.check()?;
            if let Err(error) = result {
                let outcome = rpc_outcome(error);
                for result in &mut results {
                    if result.state == EnricherItemState::Pending {
                        result.clone_from(&outcome);
                    }
                }
            }
        }
        query_scope.check()?;
        let mut store = runtime.store.lock().unwrap();
        query_scope.check()?;
        let outputs = params
            .items
            .iter()
            .zip(results)
            .filter_map(|(item, outcome)| {
                let stored = store.items.get_mut(&item.item_id)?;
                if stored.request_id != params.request_id || stored.gen != item.gen {
                    return None;
                }
                stored.state.clone_from(&outcome.state);
                stored.vector.clone_from(&outcome.vector);
                let output = item_result(item).with_state(outcome.state);
                let Some(vector) = outcome.vector else {
                    return Some(output);
                };
                Some(match &query {
                    Ok(Some(query)) => match vector.cosine(query) {
                        Some(cosine) => output.with_score("similarity", similarity(cosine)),
                        None => output.not_applicable(distinct_space(&vector.space)),
                    },
                    Ok(None) => output,
                    Err(error) if error.is::<Unavailable>() => {
                        output.with_state(EnricherItemState::Pending)
                    }
                    Err(error) => output.failed(format!("{error:#}")),
                })
            })
            .collect();
        Ok(outputs)
    }

    fn register(runtime: &Runtime, params: &EnrichBatchParams) {
        let mut store = runtime.store.lock().unwrap();
        for item in &params.items {
            let entry = store.items.entry(item.item_id);
            entry
                .and_modify(|stored| {
                    if stored.request_id <= params.request_id {
                        if stored.item_rev != item.item_rev || stored.repr != item.repr {
                            stored.vector = None;
                            stored.state = EnricherItemState::Pending;
                        }
                        stored.item_rev = item.item_rev;
                        stored.repr.clone_from(&item.repr);
                        stored.request_id = params.request_id;
                        stored.gen.clone_from(&item.gen);
                    }
                })
                .or_insert_with(|| StoredItem {
                    item_rev: item.item_rev,
                    repr: item.repr.clone(),
                    request_id: params.request_id,
                    gen: item.gen.clone(),
                    state: EnricherItemState::Pending,
                    vector: None,
                });
        }
    }

    fn rpc_outcome(error: anyhow::Error) -> Outcome {
        if error.is::<Unavailable>()
            || error.downcast_ref::<RemoteError>().is_some_and(|error| {
                matches!(
                    error.code.as_str(),
                    "shutting_down" | "busy" | "gpu_unavailable"
                )
            })
        {
            Outcome::pending()
        } else {
            Outcome::failed(format!("{error:#}"))
        }
    }

    struct Input {
        index: usize,
        path: String,
        local_primary: bool,
        stamp: Option<ContentStamp>,
    }

    impl Input {
        fn new(index: usize, item: &EnrichBatchItem, path: &str) -> Self {
            let disk_path = Path::new(path);
            let canonical = fs::canonicalize(disk_path).ok();
            let owned_path = canonical
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or(path)
                .to_owned();
            let local_primary = item.repr.role == RepresentationRole::Primary
                && item.item_key.as_str().strip_prefix("file:") == Some(owned_path.as_str());
            let stamp = file_stamp(disk_path).or_else(|| item.repr.stamp.clone());
            Self {
                index,
                path: owned_path,
                local_primary,
                stamp,
            }
        }
    }

    fn file_stamp(path: &Path) -> Option<ContentStamp> {
        let metadata = fs::metadata(path).ok()?;
        Some(ContentStamp::File {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime_ns: metadata
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(metadata.mtime_nsec()),
        })
    }

    fn approved_roots(roots: impl IntoIterator<Item = String>) -> Vec<PathBuf> {
        roots
            .into_iter()
            .filter_map(|root| fs::canonicalize(root).ok())
            .filter(|root| root.is_dir())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    #[derive(Default)]
    pub(crate) struct BulkState {
        indexed_roots: Option<(Instant, Vec<PathBuf>)>,
        indexed: BTreeMap<PathBuf, IndexSnapshot>,
        ephemeral: BTreeMap<String, Cached>,
        path_batch_size: SliceSize,
        index_batch_size: SliceSize,
    }

    struct IndexSnapshot {
        rows: Rows,
        started: SystemTime,
        observed: BTreeMap<String, ContentStamp>,
        complete: bool,
    }

    struct Cached {
        stamp: Option<ContentStamp>,
        vector: Arc<Vector>,
    }

    #[derive(Clone)]
    struct Outcome {
        state: EnricherItemState,
        vector: Option<Arc<Vector>>,
    }

    impl Outcome {
        fn pending() -> Self {
            Self {
                state: EnricherItemState::Pending,
                vector: None,
            }
        }

        fn done(vector: Arc<Vector>) -> Self {
            Self {
                state: EnricherItemState::Done,
                vector: Some(vector),
            }
        }

        fn failed(reason: impl Into<String>) -> Self {
            Self {
                state: EnricherItemState::Failed {
                    reason: reason.into(),
                },
                vector: None,
            }
        }

        fn not_applicable(reason: impl Into<String>) -> Self {
            Self {
                state: EnricherItemState::NotApplicable {
                    reason: reason.into(),
                },
                vector: None,
            }
        }

        fn from_row(row: &Row) -> Self {
            match row {
                Row::Ready(vector) => Self::done(Arc::clone(vector)),
                Row::Failed(reason) => Self::failed(reason),
                Row::NotApplicable(reason) => Self::not_applicable(reason),
                Row::Unchanged { .. } => Self::failed(
                    "media-index returned unchanged without a matching cached embedding",
                ),
            }
        }
    }

    fn collect(
        runtime: &Runtime,
        ctx: &PluginContext,
        scope: &Scope<'_>,
        params: &EnrichBatchParams,
        inputs: &[Input],
        results: &mut [Outcome],
    ) -> Result<()> {
        let mut bulk = lock_cancellable(&runtime.bulk, || scope.check())?;
        runtime.daemon.with_bulk(scope, |wire| {
            let roots = if inputs.iter().any(|input| input.local_primary) {
                let configured = runtime
                    .config
                    .roots
                    .iter()
                    .cloned()
                    .chain(panel::roots(&params.control_values));
                let mut roots = approved_roots(configured);
                let has_uncovered =
                    inputs
                        .iter()
                        .filter(|input| input.local_primary)
                        .any(|input| {
                            !roots
                                .iter()
                                .any(|root| Path::new(&input.path).starts_with(root))
                        });
                if has_uncovered {
                    if bulk
                        .indexed_roots
                        .as_ref()
                        .is_none_or(|(time, _)| time.elapsed() >= Duration::from_secs(10))
                    {
                        let indexed = match wire.indexed_roots() {
                            Ok(roots) => approved_roots(roots),
                            Err(error)
                                if error
                                    .downcast_ref::<RemoteError>()
                                    .is_some_and(|error| error.code == "unknown_command") =>
                            {
                                Vec::new()
                            }
                            Err(error) => return Err(error),
                        };
                        bulk.indexed_roots = Some((Instant::now(), indexed));
                    }
                    roots.extend(bulk.indexed_roots.as_ref().unwrap().1.iter().cloned());
                    roots.sort_unstable();
                    roots.dedup();
                }
                roots
            } else {
                Vec::new()
            };
            let mut persistent = BTreeMap::<&PathBuf, Vec<&Input>>::new();
            let mut ephemeral = Vec::new();
            for input in inputs {
                let root = input
                    .local_primary
                    .then(|| {
                        roots
                            .iter()
                            .filter(|root| Path::new(&input.path).starts_with(root))
                            .max_by_key(|root| root.components().count())
                    })
                    .flatten();
                if let Some(root) = root {
                    persistent.entry(root).or_default().push(input);
                } else if let Some(cached) = bulk.ephemeral.get(&input.path).filter(|cached| {
                    !wire.is_v2() && input.stamp.is_some() && cached.stamp == input.stamp
                }) {
                    results[input.index] = Outcome::done(Arc::clone(&cached.vector));
                } else {
                    ephemeral.push(input);
                }
            }

            for (root, items) in persistent {
                scope.check()?;
                if bulk
                    .indexed
                    .get(root)
                    .is_none_or(|snapshot| snapshot.needs_update(&items))
                {
                    let snapshot = index_root(
                        wire,
                        scope,
                        runtime,
                        ctx,
                        root,
                        &items,
                        &mut bulk.index_batch_size,
                    )?;
                    bulk.indexed.insert(root.clone(), snapshot);
                }
                let snapshot = bulk.indexed.get_mut(root).unwrap();
                for item in items {
                    if let Some(stamp) = &item.stamp {
                        snapshot.observed.insert(item.path.clone(), stamp.clone());
                    }
                    results[item.index] = match snapshot.rows.get(&item.path) {
                        Some(row) => Outcome::from_row(row),
                        None if !snapshot.complete => Outcome::pending(),
                        None => Outcome::not_applicable("File has no indexed embedding"),
                    };
                }
            }
            if !ephemeral.is_empty() {
                embed_paths(wire, scope, runtime, ctx, &mut bulk, &ephemeral, results)?;
            }
            Ok(())
        })
    }

    impl IndexSnapshot {
        fn needs_update(&self, inputs: &[&Input]) -> bool {
            !self.complete
                || inputs.iter().any(|input| {
                    if let Some(previous) = self.observed.get(&input.path) {
                        Some(previous) != input.stamp.as_ref()
                    } else {
                        let changed = fs::metadata(&input.path)
                            .and_then(|meta| meta.modified())
                            .is_ok_and(|time| time > self.started);
                        changed || !self.rows.contains_key(&input.path)
                    }
                })
        }
    }

    fn index_root(
        wire: &mut Wire<'_, '_>,
        scope: &Scope<'_>,
        runtime: &Runtime,
        ctx: &PluginContext,
        root: &Path,
        items: &[&Input],
        size: &mut SliceSize,
    ) -> Result<IndexSnapshot> {
        let root = root.to_str().context("Indexed root is not UTF-8")?;
        let started = SystemTime::now();
        let mut failures = BTreeMap::new();
        let estimate = runtime.config.device != "cpu" && wire.is_v2();
        let mut pending = wire.pending_files(root, estimate)?;
        let complete = loop {
            let previous_remaining = match pending {
                RootPending::Paused => break false,
                RootPending::Remaining(count) => count,
                RootPending::Unknown => usize::MAX,
            };
            scope.check()?;
            let start = Instant::now();
            let step = runtime.daemon.inference(
                wire,
                ctx,
                size.count.min(previous_remaining),
                previous_remaining > 0,
                |wire, device| wire.index_folders(root, size.count, device),
            )?;
            size.observe(start.elapsed(), runtime.config.batch_time);
            failures.extend(step.errors);
            if matches!(step.state.as_str(), "paused" | "waiting" | "running") {
                break false;
            }
            if step.state == "failed" {
                bail!("media-index could not index {root}");
            }
            if step.remaining == 0 {
                break true;
            }
            if step.indexed == 0 && step.remaining >= previous_remaining {
                break false;
            }
            pending = RootPending::Remaining(step.remaining);
        };
        scope.check()?;
        let mut rows = wire.vectors(root)?;
        for (path, reason) in failures {
            rows.entry(path).or_insert(Row::Failed(reason));
        }
        let observed = items
            .iter()
            .filter_map(|item| Some((item.path.clone(), item.stamp.clone()?)))
            .collect();
        Ok(IndexSnapshot {
            rows,
            started,
            observed,
            complete,
        })
    }

    fn needs_path_embedding(path: &str, known: Option<&str>, scope: &Scope<'_>) -> Result<bool> {
        if !Path::new(path).is_file() {
            return Ok(false);
        }
        let Some(known) = known else {
            return Ok(true);
        };
        let Ok(mut file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        else {
            return Ok(false);
        };
        if !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return Ok(false);
        }
        let mut sha256 = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            scope.check()?;
            let count = match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Ok(false),
            };
            sha256.update(&buffer[..count]);
        }
        Ok(hex::encode(sha256.finalize()) != known)
    }

    fn embed_paths(
        wire: &mut Wire<'_, '_>,
        scope: &Scope<'_>,
        runtime: &Runtime,
        ctx: &PluginContext,
        bulk: &mut BulkState,
        inputs: &[&Input],
        results: &mut [Outcome],
    ) -> Result<()> {
        let mut by_path = BTreeMap::<&str, Vec<&Input>>::new();
        for input in inputs {
            by_path.entry(&input.path).or_default().push(input);
        }
        let mut batches = by_path.into_iter().peekable();
        while batches.peek().is_some() {
            scope.check()?;
            let start = Instant::now();
            let batch: Vec<_> = batches.by_ref().take(bulk.path_batch_size.count).collect();
            let paths: Vec<_> = batch.iter().map(|(path, _)| (*path).to_owned()).collect();
            let known: BTreeMap<_, _> = batch
                .iter()
                .filter_map(|(path, _)| {
                    Some((*path, bulk.ephemeral.get(*path)?.vector.sha256.as_deref()?))
                })
                .collect();
            let mut may_infer = false;
            if runtime.config.device != "cpu" {
                for path in &paths {
                    if needs_path_embedding(path, known.get(path.as_str()).copied(), scope)? {
                        may_infer = true;
                        break;
                    }
                }
            }
            let mut reply =
                runtime
                    .daemon
                    .inference(wire, ctx, paths.len(), may_infer, |wire, device| {
                        wire.embed_paths(&paths, &known, device)
                    })?;
            for (path, items) in batch {
                let outcome = match reply.remove(path) {
                    Some(Row::Ready(vector)) => {
                        bulk.ephemeral.insert(path.to_owned(), Cached { stamp: items[0].stamp.clone(), vector: Arc::clone(&vector) });
                        Outcome::done(vector)
                    }
                    Some(Row::Unchanged { space, sha256 }) => bulk.ephemeral.get(path)
                        .filter(|cached| cached.vector.space == space && cached.vector.sha256.is_some() && cached.vector.sha256 == sha256)
                        .map_or_else(|| Outcome::failed("media-index returned unchanged without a matching cached embedding"),
                                     |cached| Outcome::done(Arc::clone(&cached.vector))),
                    Some(row) => {
                        bulk.ephemeral.remove(path);
                        Outcome::from_row(&row)
                    }
                    None => {
                        bulk.ephemeral.remove(path);
                        Outcome::not_applicable("File has no embedding")
                    }
                };
                for item in items {
                    results[item.index].clone_from(&outcome);
                }
            }
            bulk.path_batch_size
                .observe(start.elapsed(), runtime.config.batch_time);
        }
        Ok(())
    }

    struct SliceSize {
        count: usize,
    }

    impl Default for SliceSize {
        fn default() -> Self {
            Self { count: 1 }
        }
    }

    impl SliceSize {
        fn observe(&mut self, elapsed: Duration, target: Duration) {
            let ratio = (target.as_secs_f64() / elapsed.as_secs_f64()).clamp(0.25, 2.0);
            self.count = ((self.count as f64 * ratio).round() as usize).clamp(1, 32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_fallback_is_explicitly_not_applicable() {
        assert_eq!(
            unix_only(),
            EnricherItemState::NotApplicable {
                reason: "media-index is Unix-only".into()
            }
        );
    }
}
