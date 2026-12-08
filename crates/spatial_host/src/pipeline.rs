use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use spatial_api::{
    ControlPersist, ControlValue, ControlValues, ControlWidget, ProjectionPage, ProjectionRequest,
    SourceEntry, UrlCatalog, ViewKeyInput,
};
use spatial_plugin_protocol::content::{methods::*, SelectorMatch};
use spatial_plugin_protocol::panel_ast::{strip_plugin_controls, PluginSectionInput};
use spatial_plugin_protocol::{
    CanonicalPluginId, EnrichBatchParams, EnrichBatchResult, EnrichItemOutput, EnricherDecl,
    EnricherItemState, FacetColumn, FacetSchema, FacetValue, ItemKey, LayoutFacetInputs,
    LayoutProjectParams, LayoutProjectResult, MediaFetchParams, MediaFetchResult, Representation,
    RepresentationAccess, ScoreAxisPolicy, SourceIngestParams, SourceItem, SourceItemsBatchParams,
    SourceValidateParams, SourceValidateResult,
};

use crate::catalog::{
    approved_path, dock_point, generation, layout_columns, local_source_paths, qualify,
    validated_source_roots, Attachments, Catalog, Enricher, Fence, Identities, Item, Origin,
    ScoreBindings, ScoreFilter,
};
use crate::composer::{self, Panel, PanelInput, Rejection, HIGHLIGHT, LAYOUT, PLACE, UNMAPPED};
use crate::core_builtin::{self, GRID, LOCAL_FS};
use crate::supervisor::{
    CallOptions, Failure, PendingCall, Plugin, ReadGrant, SourceReadRoots, Supervisor,
};

const LOCAL_RESCAN: Duration = Duration::from_secs(3);
const PENDING_RETRY_DELAY: Duration = Duration::from_secs(2);
const JOB_TIMEOUT: Duration = Duration::from_secs(25);
const ENRICH_TIMEOUT: Duration = Duration::from_secs(120);
const SOURCE_CONCURRENCY: usize = 4;
const SOURCE_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const BATCH_SIZE: usize = 16;
const MAX_PAGE: usize = 100_000;
const DIMENSIONS_AXES: [&str; 3] = ["x_axis", "y_axis", "z_axis"];

pub struct Pipeline {
    pub catalog: Catalog,
    pub values: ControlValues,
    pub rejection: Option<Rejection>,
    pub deferred_rejections: VecDeque<Rejection>,
    pub applied_submit: u64,
    pub request: ProjectionRequest,
    pub plugins: BTreeMap<String, Plugin>,
    pub supervisor: Supervisor,
    cache: PathBuf,
    session: u64,
    entries: Vec<SourceEntry>,
    source_specs: BTreeMap<SourceKey, (Origin, SourceEntry)>,
    next_origin: usize,
    source_validation: BTreeMap<SourceKey, SourceValidation>,
    source_read_roots: SourceReadRoots,
    scan: Option<Scan>,
    cancelled: Arc<AtomicBool>,
    scan_seen: BTreeMap<Origin, BTreeSet<ItemKey>>,
    scan_due: Instant,
    scan_started: bool,
    extensions: BTreeSet<String>,
    probe: Option<Probe>,
    probed: BTreeMap<u64, u64>,
    unapproved_probes: BTreeSet<u64>,
    sources: BTreeMap<SourceKey, SourceWork>,
    pub source_notices: BTreeMap<(usize, &'static str), Value>,
    layouts: BTreeMap<String, CachedLayout>,
    enrichment_layout_rev: BTreeMap<String, u64>,
    pending_layout: Option<LayoutWork>,
    layout_attempt: Option<String>,
    failed_layout: Option<(String, String)>,
    layout_input_rev: Option<(String, String)>,
    submits: VecDeque<Submit>,
    last_submit: u64,
    sections: BTreeMap<(String, String), Vec<Value>>,
    schemas: BTreeMap<String, FacetSchema>,
    enrichment: BTreeMap<(String, Enricher), EnrichWork>,
    retry_batches: BTreeMap<(String, Enricher), VecDeque<Vec<u64>>>,
    pending_retry: BTreeMap<(String, Enricher, u64), PendingRetry>,
    poisoned: BTreeMap<(Enricher, u64), String>,
    fetches: BTreeMap<(u64, usize), Fetch>,
    fetch_attempted: BTreeMap<(u64, usize), String>,
    known_scores: BTreeSet<String>,
    announced: BTreeSet<(String, String, u64, u64)>,
}

type SourceKey = (String, String, usize);

enum SourceValidation {
    Pending(PendingCall),
    Settled(BTreeSet<PathBuf>),
}

struct SourceWork {
    origin: Origin,
    generation: u64,
    config_rev: u64,
    ingest: u64,
    seen: BTreeSet<ItemKey>,
    warnings: BTreeSet<String>,
    complete: bool,
    failed: bool,
    replied: Option<Instant>,
    call: Option<PendingCall>,
}

struct Scan {
    rx: Receiver<ScanEvent>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

enum ScanEvent {
    Items(Origin, Vec<SourceItem>),
    Notice(Origin, Option<String>),
    Complete,
}

type ProbeOutput = (BTreeMap<String, FacetValue>, Vec<Representation>);

struct Probe {
    id: u64,
    primary_rev: u64,
    rx: Receiver<ProbeOutput>,
}

#[derive(Clone)]
struct Submit {
    seq: u64,
    section: String,
    alias: String,
    layout: Option<String>,
    activated: String,
    changes: ControlValues,
}

struct LayoutWork {
    id: String,
    catalog_id: String,
    signature: String,
    request_key: String,
    call: PendingCall,
    submit: Option<Submit>,
}

struct CachedLayout {
    catalog_id: String,
    result: LayoutProjectResult,
}

struct EnrichWork {
    call: PendingCall,
    fences: BTreeMap<u64, (Fence, String)>,
    generation: u64,
    submit: Option<Submit>,
}

struct PendingRetry {
    due: Instant,
    background: bool,
}

struct Fetch {
    call: PendingCall,
    origin: Origin,
    key: ItemKey,
    repr: Representation,
    generation: u64,
    item_rev: u64,
}

#[derive(Clone)]
pub struct Scene {
    pub frame: String,
    pub page: ProjectionPage,
    pub panel: Panel,
    pub view_key: ViewKeyInput,
    pub submit_seq: u64,
    pub roots: Vec<String>,
    pub complete: bool,
}

impl Pipeline {
    pub fn new(
        supervisor: Supervisor,
        session: u64,
        cache: PathBuf,
        request: ProjectionRequest,
        identities: Identities,
    ) -> Self {
        let mut pipeline = Self {
            catalog: Catalog::with_identities(identities),
            values: request.control_values.clone(),
            rejection: None,
            deferred_rejections: VecDeque::new(),
            applied_submit: 0,
            request,
            plugins: BTreeMap::new(),
            supervisor,
            cache,
            session,
            entries: Vec::new(),
            source_specs: BTreeMap::new(),
            next_origin: 0,
            source_validation: BTreeMap::new(),
            source_read_roots: Arc::default(),
            scan: None,
            cancelled: Arc::default(),
            scan_seen: BTreeMap::new(),
            scan_due: Instant::now(),
            scan_started: false,
            extensions: BTreeSet::new(),
            probe: None,
            probed: BTreeMap::new(),
            unapproved_probes: BTreeSet::new(),
            sources: BTreeMap::new(),
            source_notices: BTreeMap::new(),
            layouts: BTreeMap::new(),
            enrichment_layout_rev: BTreeMap::new(),
            pending_layout: None,
            layout_attempt: None,
            failed_layout: None,
            layout_input_rev: None,
            submits: VecDeque::new(),
            last_submit: 0,
            sections: BTreeMap::new(),
            schemas: BTreeMap::new(),
            enrichment: BTreeMap::new(),
            retry_batches: BTreeMap::new(),
            pending_retry: BTreeMap::new(),
            poisoned: BTreeMap::new(),
            fetches: BTreeMap::new(),
            fetch_attempted: BTreeMap::new(),
            known_scores: BTreeSet::new(),
            announced: BTreeSet::new(),
        };
        pipeline.refresh_plugins();
        pipeline.configure_sources();
        pipeline
    }

    pub fn update_request(&mut self, request: ProjectionRequest) -> Result<Option<Rejection>> {
        if request.submit_seq != 0 && request.submit_seq <= self.last_submit {
            return Ok(None);
        }
        self.last_submit = self.last_submit.max(request.submit_seq);
        let layout = self.active_layout();
        let default_frame = LayoutProjectResult::default();
        let cached = self.layouts.get(&layout).map(|cached| &cached.result);
        let frame = cached.unwrap_or(&default_frame);
        let policy = cached.map(|cached| cached.score_axis).unwrap_or_else(|| {
            self.layout_plugin(&layout)
                .map_or(ScoreAxisPolicy::ZOverride, |(_, decl)| decl.score_axis)
        });
        let panel = self.panel(&layout, frame, policy)?;
        let unchanged_sources = request.roots == self.request.roots
            && request.sources == self.request.sources
            && request.url_catalogs == self.request.url_catalogs;
        if let Some(activated) = request.activated.as_deref() {
            let Some((section, ids)) = panel.submit_scope(activated) else {
                anyhow::bail!("Unknown control {activated}");
            };
            let widget = panel.typed.find(activated).expect("scoped widget");
            let rejected = |message| Rejection {
                submit_seq: request.submit_seq,
                section: section.into(),
                message,
                clear_drafts: false,
            };
            if widget.disabled() || !widget.submits() {
                let rejection = rejected("This control cannot be submitted".to_owned());
                self.rejection = Some(rejection.clone());
                return Ok(Some(rejection));
            }
            let mut changes = ControlValues::new();
            for id in &ids {
                if let Some(value) = request.control_values.get(id) {
                    let control = panel.typed.find(id).expect("scoped value");
                    if !valid_value(control, value) {
                        let rejection = rejected(format!("Invalid value for {}", control.label()));
                        self.rejection = Some(rejection.clone());
                        return Ok(Some(rejection));
                    }
                    changes.insert(id.clone(), value.clone());
                }
            }
            let plugin = activated.split_once("::").map(|(alias, _)| alias);
            let active = self.active_layout();
            let active_alias = active.split_once("::").map(|(alias, _)| alias);
            let deferred = plugin.filter(|alias| {
                self.plugins.values().any(|candidate| {
                    candidate.alias.as_str() == *alias
                        && (active_alias == Some(*alias)
                            || !candidate.manifest.enrichers.is_empty())
                })
            });
            if let Some(alias) = deferred {
                self.submits.push_back(Submit {
                    seq: request.submit_seq,
                    section: section.into(),
                    alias: alias.into(),
                    layout: (active_alias == Some(alias)).then_some(active),
                    activated: activated.into(),
                    changes,
                });
            } else {
                self.values.extend(changes);
                self.applied_submit = self.applied_submit.max(request.submit_seq);
            }
        } else {
            self.values.extend(request.control_values.clone());
            self.applied_submit = self.applied_submit.max(request.submit_seq);
        }
        self.rejection = None;
        self.request = request;
        if !unchanged_sources {
            self.configure_sources();
        }
        Ok(None)
    }

    fn configure_sources(&mut self) {
        self.entries = if self.request.sources.is_empty() {
            self.request
                .url_catalogs
                .iter()
                .map(UrlCatalog::to_source_entry)
                .collect()
        } else {
            self.request.sources.clone()
        };
        for configured in &self.request.roots {
            let canonical = core_builtin::canonical_local_root(Path::new(configured)).ok();
            if self.entries.iter().any(|entry| {
                entry.plugin_id == LOCAL_FS
                    && core_builtin::local_path(&entry.config).is_some_and(|path| {
                        path == configured
                            || canonical.as_ref().is_some_and(|canonical| {
                                Path::new(path).canonicalize().as_ref().ok() == Some(canonical)
                            })
                    })
            }) {
                continue;
            }
            let path = canonical
                .as_deref()
                .and_then(Path::to_str)
                .unwrap_or(configured);
            self.entries.push(SourceEntry {
                plugin_id: LOCAL_FS.into(),
                entry_id: path.to_owned(),
                config: BTreeMap::from([("path".into(), ControlValue::Text(path.to_owned()))]),
            });
        }
        let roots = core_builtin::canonical_roots(
            self.entries
                .iter()
                .filter(|entry| entry.plugin_id == LOCAL_FS)
                .filter_map(|entry| core_builtin::local_path(&entry.config).map(str::to_owned)),
        );
        if roots != self.catalog.roots {
            self.catalog.roots = roots;
            self.unapproved_probes.retain(|id| {
                self.catalog
                    .item(*id)
                    .and_then(Item::primary_file)
                    .is_some_and(|(_, _, path)| {
                        if approved_path(Path::new(path), &self.catalog.roots).is_some() {
                            self.probed.remove(id);
                            false
                        } else {
                            true
                        }
                    })
            });
        }
        let mut previous = std::mem::take(&mut self.source_specs);
        let mut duplicates = BTreeMap::new();
        let mut order = BTreeMap::new();
        let mut changed_local = false;
        for (index, entry) in self.entries.iter().enumerate() {
            let entry_id = if entry.entry_id.is_empty() {
                signature(&entry.config)
            } else {
                entry.entry_id.clone()
            };
            let count = duplicates
                .entry((entry.plugin_id.clone(), entry_id.clone()))
                .or_insert(0);
            let key = (entry.plugin_id.clone(), entry_id, *count);
            *count += 1;
            let origin = match previous.remove(&key) {
                Some((origin, old)) => {
                    if old.config != entry.config {
                        self.source_validation.remove(&key);
                        if let Some(work) = self.sources.remove(&key) {
                            self.supervisor.unlisten_source(work.ingest);
                        }
                        self.catalog.reconcile(&origin, &BTreeSet::new());
                        self.source_notices
                            .retain(|(order, _), _| *order != origin.order);
                        changed_local |= entry.plugin_id == LOCAL_FS;
                    }
                    origin
                }
                None => {
                    let origin = Origin {
                        order: self.next_origin,
                        plugin_id: entry.plugin_id.clone(),
                        alias: self.plugins.get(&entry.plugin_id).map_or_else(
                            || entry.plugin_id.clone(),
                            |plugin| plugin.alias.to_string(),
                        ),
                    };
                    self.next_origin += 1;
                    changed_local |= entry.plugin_id == LOCAL_FS;
                    origin
                }
            };
            order.insert(origin.order, index);
            self.source_specs.insert(key, (origin, entry.clone()));
        }
        for (key, (origin, _)) in previous {
            self.source_validation.remove(&key);
            if let Some(work) = self.sources.remove(&key) {
                self.supervisor.unlisten_source(work.ingest);
            }
            self.catalog.reconcile(&origin, &BTreeSet::new());
            self.source_notices
                .retain(|(order, _), _| *order != origin.order);
            changed_local |= origin.plugin_id == LOCAL_FS;
        }
        self.catalog.set_origin_order(order);
        self.refresh_source_read_roots();
        if changed_local {
            self.scan = None;
            self.scan_due = Instant::now();
            self.scan_started = false;
        }
    }

    pub fn refresh_plugins(&mut self) {
        let Ok(plugins) = self.supervisor.plugins() else {
            return;
        };
        let updated: BTreeMap<_, _> = plugins
            .into_iter()
            .map(|plugin| (plugin.id.to_string(), plugin))
            .collect();
        let extensions: BTreeSet<_> = updated
            .values()
            .filter(|plugin| plugin.enabled)
            .flat_map(|plugin| plugin.manifest.enrichers.iter())
            .flat_map(|enricher| &enricher.accepts)
            .flat_map(|selector| &selector.extensions)
            .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
            .collect();
        if extensions != self.extensions {
            self.extensions = extensions;
            self.scan_due = Instant::now();
            self.scan = None;
        }
        let disabled: Vec<_> = self
            .plugins
            .iter()
            .filter(|(id, old)| {
                old.enabled && updated.get(*id).is_none_or(|plugin| !plugin.enabled)
            })
            .map(|(id, old)| (id.clone(), old.clone()))
            .collect();
        for (id, plugin) in &disabled {
            self.sources.retain(|_, work| {
                if &work.origin.plugin_id != id {
                    return true;
                }
                self.catalog.reconcile(&work.origin, &BTreeSet::new());
                self.supervisor.unlisten_source(work.ingest);
                false
            });
            let mut cancelled = Vec::new();
            self.enrichment.retain(|(owner, _), work| {
                if owner == id {
                    cancelled.extend(work.submit.take());
                    false
                } else {
                    true
                }
            });
            self.pending_retry.retain(|(owner, _, _), _| owner != id);
            for decl in &plugin.manifest.enrichers {
                self.catalog.withdraw(&enricher(plugin, decl));
            }
            let (rejected, retained): (VecDeque<_>, VecDeque<_>) =
                std::mem::take(&mut self.submits)
                    .into_iter()
                    .partition(|submit| submit.alias == plugin.alias.as_str());
            self.submits = retained;
            for submit in rejected.into_iter().chain(cancelled) {
                self.reject(&submit, "Plugin became unavailable".into(), false);
            }
        }
        self.source_validation.retain(|(id, _, _), _| {
            self.plugins
                .get(id)
                .zip(updated.get(id))
                .is_some_and(|(old, new)| {
                    new.enabled
                        && new.config_rev == old.config_rev
                        && new.worker_gen == old.worker_gen
                })
        });
        self.plugins = updated;
        self.refresh_source_read_roots();
    }

    pub fn restart(&mut self, plugin_id: &str, generation: u64) {
        if self
            .plugins
            .get(plugin_id)
            .is_some_and(|plugin| plugin.worker_gen > generation)
        {
            return;
        }
        self.sources.retain(|_, work| {
            if work.origin.plugin_id != plugin_id {
                return true;
            }
            self.catalog.invalidate_streams(&work.origin);
            self.supervisor.unlisten_source(work.ingest);
            false
        });
        self.source_validation
            .retain(|(id, _, _), _| id != plugin_id);
        self.refresh_source_read_roots();
        self.fetches
            .retain(|_, fetch| fetch.origin.plugin_id != plugin_id);
        self.fetch_attempted.clear();
        self.announced.retain(|(id, _, _, _)| id != plugin_id);
        self.pending_retry.retain(|(id, _, _), _| id != plugin_id);
    }

    pub fn session_id(&self) -> u64 {
        self.session
    }

    pub fn ingest_for_origin(&self, origin: &Origin) -> Option<u64> {
        self.sources
            .values()
            .find(|work| &work.origin == origin)
            .map(|work| work.ingest)
    }

    pub fn source_batch(&mut self, plugin: &str, generation: u64, batch: SourceItemsBatchParams) {
        let Some(work) = self.sources.values_mut().find(|work| {
            work.origin.plugin_id == plugin
                && work.ingest == batch.ingest_id
                && work.generation == generation
        }) else {
            return;
        };
        for item in batch.items {
            work.seen.insert(item.item_key.clone());
            self.catalog.upsert(&work.origin, item);
        }
        for key in batch.removals {
            work.seen.remove(&key);
            self.catalog.remove(&work.origin, &key);
        }
        if let Some(message) = batch.progress_message {
            source_progress(
                &mut self.source_notices,
                &work.origin,
                work.seen.len(),
                message,
            );
        } else if !work.complete && !work.seen.is_empty() {
            let count = work.seen.len();
            source_progress(
                &mut self.source_notices,
                &work.origin,
                count,
                format!("Discovered {count} items"),
            );
        }
        if !batch.warnings.is_empty() {
            work.warnings.extend(batch.warnings.iter().cloned());
            source_notice(
                &mut self.source_notices,
                &work.origin,
                "warning",
                batch.warnings.join("\n"),
            );
        }
        if batch.complete && !work.failed {
            self.catalog.reconcile(&work.origin, &work.seen);
            work.complete = true;
        }
        self.supervisor.credit(plugin, batch.ingest_id);
    }

    fn start_sources(&mut self, now: Instant) {
        let mut running = BTreeMap::<String, usize>::new();
        for work in self.sources.values().filter(|work| work.call.is_some()) {
            *running.entry(work.origin.plugin_id.clone()).or_default() += 1;
        }
        for (key, (origin, entry)) in &mut self.source_specs {
            let id = &entry.plugin_id;
            if id == LOCAL_FS || running.get(id).copied().unwrap_or_default() >= SOURCE_CONCURRENCY
            {
                continue;
            }
            if !self.plugins.get(id).is_some_and(|plugin| {
                plugin.enabled
                    && !plugin.manifest.sources.is_empty()
                    && !matches!(
                        plugin.status,
                        spatial_api::PluginStatus::Error | spatial_api::PluginStatus::Unknown
                    )
            }) {
                source_notice(
                    &mut self.source_notices,
                    origin,
                    "error",
                    format!("Source plugin {id} is unavailable"),
                );
                continue;
            }
            let Some(plugin) = self
                .plugins
                .get(id)
                .filter(|plugin| plugin.status == spatial_api::PluginStatus::Running)
            else {
                continue;
            };
            if let Some(work) = self.sources.get(key) {
                if work.generation == plugin.worker_gen && work.config_rev == plugin.config_rev {
                    continue;
                }
            }
            if let Some(old) = self.sources.remove(key) {
                self.supervisor.unlisten_source(old.ingest);
                self.catalog.invalidate_streams(&old.origin);
            }
            if origin.alias != plugin.alias.as_str() {
                self.catalog.reconcile(origin, &BTreeSet::new());
                origin.alias = plugin.alias.to_string();
            }
            if local_source_paths(&entry.config).next().is_some() {
                let validation = self
                    .source_validation
                    .entry(key.clone())
                    .or_insert_with(|| {
                        match self.supervisor.call(
                            id,
                            SOURCE_VALIDATE,
                            &SourceValidateParams {
                                config: entry.config.clone(),
                            },
                            JOB_TIMEOUT,
                        ) {
                            Ok(call) => SourceValidation::Pending(call),
                            Err(_) => SourceValidation::Settled(BTreeSet::new()),
                        }
                    });
                if let SourceValidation::Pending(call) = validation {
                    let Some(result) = call.try_result::<SourceValidateResult>() else {
                        continue;
                    };
                    let roots = result.ok().filter(|result| result.valid).map_or_else(
                        BTreeSet::new,
                        |result| {
                            let normalized = result.normalized.as_ref().unwrap_or(&entry.config);
                            validated_source_roots(&entry.config, normalized)
                        },
                    );
                    *validation = SourceValidation::Settled(roots);
                }
            }
            let ingest = self.supervisor.id();
            let result = self
                .supervisor
                .listen_source(id, ingest, self.session)
                .and_then(|()| {
                    self.supervisor.call(
                        id,
                        SOURCE_INGEST,
                        &SourceIngestParams {
                            ingest_id: ingest,
                            entries: vec![entry.clone()],
                            credit_window: 4,
                        },
                        SOURCE_TIMEOUT,
                    )
                });
            self.source_notices
                .retain(|(order, _), _| *order != origin.order);
            let (call, failed) = match result {
                Ok(call) => {
                    *running.entry(id.clone()).or_default() += 1;
                    source_progress(
                        &mut self.source_notices,
                        origin,
                        0,
                        format!("Loading {}", origin.alias),
                    );
                    (Some(call), false)
                }
                Err(error) => {
                    self.supervisor.unlisten_source(ingest);
                    source_notice(
                        &mut self.source_notices,
                        origin,
                        "error",
                        format!("{}: {error}", origin.alias),
                    );
                    (None, true)
                }
            };
            self.sources.insert(
                key.clone(),
                SourceWork {
                    origin: origin.clone(),
                    generation: plugin.worker_gen,
                    config_rev: plugin.config_rev,
                    ingest,
                    seen: BTreeSet::new(),
                    warnings: BTreeSet::new(),
                    complete: false,
                    failed,
                    replied: None,
                    call,
                },
            );
        }
        self.refresh_source_read_roots();
        for work in self.sources.values_mut() {
            if let Some(result) = work
                .call
                .as_mut()
                .and_then(PendingCall::try_result::<Value>)
            {
                work.call = None;
                match result {
                    Ok(_) => work.replied = Some(now),
                    Err(error) => {
                        source_notice(
                            &mut self.source_notices,
                            &work.origin,
                            "error",
                            format!("{}: {error}", work.origin.alias),
                        );
                        work.failed = true;
                    }
                }
            }
            if !work.complete
                && !work.failed
                && work
                    .replied
                    .is_some_and(|time| now - time >= Duration::from_secs(2))
            {
                // The RPC reply can overtake batches waiting in the host's bounded event queue.
                source_notice(
                    &mut self.source_notices,
                    &work.origin,
                    "error",
                    format!("{} ended without a final source batch", work.origin.alias),
                );
                work.failed = true;
            }
        }
    }

    fn poll_scan(&mut self, now: Instant) {
        if self.scan.is_none() && now >= self.scan_due {
            self.start_scan();
        }
        for _ in 0..64 {
            let event = match self.scan.as_ref().map(|scan| scan.rx.try_recv()) {
                Some(Ok(event)) => event,
                Some(Err(TryRecvError::Disconnected)) => {
                    self.scan = None;
                    self.scan_due = now + LOCAL_RESCAN;
                    break;
                }
                _ => break,
            };
            match event {
                ScanEvent::Items(origin, items) => {
                    let seen = self.scan_seen.entry(origin.clone()).or_default();
                    for source in items {
                        seen.insert(source.item_key.clone());
                        self.catalog.upsert(&origin, source);
                    }
                    let count = seen.len();
                    source_progress(
                        &mut self.source_notices,
                        &origin,
                        count,
                        format!("Scanned {count} files"),
                    );
                }
                ScanEvent::Notice(origin, message) => {
                    if let Some(message) = message {
                        source_notice(&mut self.source_notices, &origin, "warning", message);
                    } else {
                        self.source_notices.remove(&(origin.order, "warning"));
                    }
                }
                ScanEvent::Complete => {
                    let mut seen = std::mem::take(&mut self.scan_seen);
                    for origin in self
                        .catalog
                        .origins()
                        .filter(|origin| origin.plugin_id == LOCAL_FS)
                    {
                        seen.entry(origin.clone()).or_default();
                    }
                    for (origin, seen) in seen {
                        self.catalog.reconcile(&origin, &seen);
                    }
                    self.scan = None;
                    self.scan_due = now + LOCAL_RESCAN;
                    break;
                }
            }
        }
    }

    fn start_scan(&mut self) {
        self.scan_started = true;
        self.scan_seen.clear();
        let mut roots = Vec::new();
        let initial_scan = self.probed.is_empty();
        for (origin, entry) in self.source_specs.values() {
            if entry.plugin_id != LOCAL_FS {
                continue;
            }
            let root = core_builtin::local_path(&entry.config);
            let validated = root
                .ok_or_else(|| "Local source requires a path".to_owned())
                .and_then(|path| {
                    core_builtin::canonical_local_root(Path::new(path))
                        .map_err(|error| format!("Local source {path} is unavailable: {error}"))
                })
                .and_then(|path| {
                    if self.catalog.roots.contains(&path) {
                        Ok(path)
                    } else {
                        Err(format!(
                            "Local source {} changed after validation; reload the catalog",
                            path.display()
                        ))
                    }
                });
            match validated {
                Ok(root) => {
                    if initial_scan {
                        source_progress(
                            &mut self.source_notices,
                            origin,
                            0,
                            format!("Scanning {}", root.display()),
                        );
                    }
                    roots.push((origin.clone(), root));
                }
                Err(message) => source_notice(&mut self.source_notices, origin, "warning", message),
            }
        }
        let extensions = self.extensions.clone();
        let excluded = self.scan_exclusions();
        let (tx, rx) = mpsc::sync_channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.scan = Some(Scan {
            rx,
            cancelled: cancelled.clone(),
        });
        thread::spawn(move || {
            for (origin, root) in roots {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let mut batch = Vec::new();
                let notices = core_builtin::walk_local(
                    &root,
                    &extensions,
                    &excluded,
                    || cancelled.load(Ordering::Acquire),
                    |item| {
                        batch.push(item);
                        batch.len() < 64
                            || tx
                                .send(ScanEvent::Items(origin.clone(), std::mem::take(&mut batch)))
                                .is_ok()
                    },
                );
                if !batch.is_empty() && tx.send(ScanEvent::Items(origin.clone(), batch)).is_err() {
                    return;
                }
                let message = (!notices.is_empty()).then(|| notices.join(". "));
                if tx.send(ScanEvent::Notice(origin, message)).is_err() {
                    return;
                }
            }
            let _ = tx.send(ScanEvent::Complete);
        });
    }

    fn scan_exclusions(&self) -> BTreeSet<PathBuf> {
        std::iter::once(self.cache.clone())
            .chain(
                self.plugins
                    .values()
                    .map(|plugin| plugin.data_dir.join("cache")),
            )
            .chain(
                self.plugins
                    .get(UrlCatalog::SOURCE_PLUGIN_ID)
                    .and_then(|plugin| plugin.settings.get("cache_dir"))
                    .map(ControlValue::as_text)
                    .filter(|dir| !dir.trim().is_empty())
                    .into_iter()
                    .flat_map(|dir| {
                        let version_dir = PathBuf::from(dir.trim())
                            .join(spatial_plugin_url_catalog::CACHE_VERSION_DIR);
                        ["catalogs", "downloads"].map(|name| version_dir.join(name))
                    }),
            )
            .chain(core_builtin::legacy_url_cache())
            .filter_map(|path| path.canonicalize().ok())
            .collect()
    }

    fn refresh_source_read_roots(&mut self) {
        let mut roots_by_plugin = BTreeMap::<_, BTreeSet<_>>::new();
        for ((owner, _, _), validation) in &self.source_validation {
            if let SourceValidation::Settled(roots) = validation {
                if !roots.is_empty() {
                    roots_by_plugin
                        .entry(owner.clone())
                        .or_default()
                        .extend(roots.iter().cloned());
                }
            }
        }
        let roots: BTreeMap<_, Vec<_>> = roots_by_plugin
            .into_iter()
            .map(|(owner, roots)| (owner, roots.into_iter().collect()))
            .collect();
        let previous = {
            let mut current = self.source_read_roots.write().expect("source roots");
            if *current == roots {
                return;
            }
            std::mem::replace(&mut *current, roots.clone())
        };
        let changed: Vec<_> = self
            .catalog
            .items()
            .filter_map(|item| {
                let (owner, _, path) = item.primary_file()?;
                let approved = |roots: &BTreeMap<String, Vec<PathBuf>>| {
                    roots
                        .get(&owner.plugin_id)
                        .is_some_and(|roots| approved_path(Path::new(path), roots).is_some())
                };
                (approved(&previous) != approved(&roots)).then_some(item.id)
            })
            .collect();
        for id in changed {
            self.probed.remove(&id);
            if self.probe.as_ref().is_some_and(|probe| probe.id == id) {
                self.probe = None;
            }
            self.catalog.probe(id, BTreeMap::new(), Vec::new());
        }
    }

    fn poll_probe(&mut self) {
        self.unapproved_probes
            .retain(|id| self.catalog.item(*id).is_some());
        if let Some(probe) = &self.probe {
            match probe.rx.try_recv() {
                Ok((facets, reprs)) => {
                    if self
                        .catalog
                        .item(probe.id)
                        .is_some_and(|item| item.primary_rev == probe.primary_rev)
                    {
                        self.catalog.probe(probe.id, facets, reprs);
                    }
                    self.probe = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.probe = None;
                }
                Err(TryRecvError::Empty) => return,
            }
        }
        for _ in 0..64 {
            let next = self.catalog.items().find_map(|item| {
                if self.probed.get(&item.id) == Some(&item.primary_rev) {
                    return None;
                }
                let file = item.primary_file();
                let repr = file.and_then(|(owner, repr, path)| {
                    self.approved_representation(Path::new(path), Some(owner))
                        .then(|| repr.clone())
                });
                Some((item.id, item.primary_rev, file.is_some(), repr))
            });
            let Some((id, primary_rev, has_file, repr)) = next else {
                return;
            };
            self.probed.insert(id, primary_rev);
            let Some(repr) = repr else {
                if has_file {
                    self.unapproved_probes.insert(id);
                }
                continue;
            };
            self.unapproved_probes.remove(&id);
            if repr.mime.starts_with("video/") || repr.mime.starts_with("audio/") {
                let cache = self.cache.join("posters");
                let cancelled = self.cancelled.clone();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(core_builtin::probe_file_cancellable(&repr, &cache, || {
                        cancelled.load(Ordering::Acquire)
                    }));
                });
                self.probe = Some(Probe {
                    id,
                    primary_rev,
                    rx,
                });
                return;
            }
            let (facets, reprs) = core_builtin::probe_file(&repr, &self.cache);
            self.catalog.probe(id, facets, reprs);
        }
    }

    fn representation_roots(&self, owner: Option<&Origin>) -> Vec<PathBuf> {
        let mut roots = self.catalog.roots.clone();
        roots.push(self.cache.clone());
        if let Some(plugin) = owner.and_then(|origin| self.plugins.get(&origin.plugin_id)) {
            roots.push(plugin.data_dir.clone());
            if matches!(&plugin.id, CanonicalPluginId::Builtin(name) if name == "url-catalog") {
                roots.extend(core_builtin::legacy_url_cache());
            }
        }
        roots
    }

    fn approved_representation(&self, path: &Path, owner: Option<&Origin>) -> bool {
        approved_path(path, &self.representation_roots(owner)).is_some()
            || owner.is_some_and(|origin| {
                self.source_read_roots
                    .read()
                    .expect("source roots")
                    .get(&origin.plugin_id)
                    .is_some_and(|roots| approved_path(path, roots).is_some())
            })
    }

    pub fn tick(&mut self, now: Instant) {
        self.refresh_plugins();
        self.poll_scan(now);
        self.start_sources(now);
        self.poll_probe();
        self.poll_fetches();
        self.poll_enrichers();
        self.poll_layout();
    }

    fn discovery_active(&self) -> bool {
        !self.scan_started
            || self.scan.is_some()
            || self.probe.is_some()
            || self
                .catalog
                .items()
                .any(|item| self.probed.get(&item.id) != Some(&item.primary_rev))
            || self.source_specs.iter().any(|(key, (_, entry))| {
                entry.plugin_id != LOCAL_FS
                    && self.plugins.get(&entry.plugin_id).is_some_and(|plugin| {
                        plugin.enabled
                            && !plugin.manifest.sources.is_empty()
                            && !matches!(
                                plugin.status,
                                spatial_api::PluginStatus::Error
                                    | spatial_api::PluginStatus::Unknown
                            )
                    })
                    && self
                        .sources
                        .get(key)
                        .is_none_or(|work| !work.failed && (!work.complete || work.call.is_some()))
            })
    }

    pub fn ingest_active(&self) -> bool {
        self.discovery_active() || !self.enrichment.is_empty() || !self.fetches.is_empty()
    }

    pub fn layout_handoff_pending(&self, previous_layout: &str) -> bool {
        let active = self.active_layout();
        if active == previous_layout {
            return false;
        }
        if self
            .pending_layout
            .as_ref()
            .is_some_and(|work| work.id == active)
        {
            return true;
        }
        !self.layouts.contains_key(&active)
            && self
                .layout_plugin(&active)
                .is_some_and(|(plugin, _)| plugin.status == spatial_api::PluginStatus::Running)
            && !self.failed_layout.as_ref().is_some_and(|(id, signature)| {
                id == &active
                    && self
                        .layout_input_rev
                        .as_ref()
                        .is_some_and(|(_, current)| current == signature)
            })
    }

    pub fn initial_load_settled(&self) -> bool {
        let active = self.active_layout();
        !self.discovery_active()
            && self.fetches.is_empty()
            && self.pending_layout.is_none()
            && self
                .layout_plugin(&active)
                .is_none_or(|(plugin, _)| !self.layout_enrichment_active(plugin))
            && (active == GRID
                || self.layouts.contains_key(&active)
                || self
                    .failed_layout
                    .as_ref()
                    .is_some_and(|(id, _)| id == &active)
                || self
                    .layout_plugin(&active)
                    .is_some_and(|(plugin, _)| plugin.status == spatial_api::PluginStatus::Error))
    }

    fn layout_enrichment_active(&self, plugin: &Plugin) -> bool {
        let owner = plugin.id.to_string();
        plugin.status == spatial_api::PluginStatus::Running
            && (self.enrichment.keys().any(|(id, _)| id == &owner)
                || self.pending_retry.iter().any(|((id, _, item), retry)| {
                    id == &owner && !retry.background && self.catalog.item(*item).is_some()
                })
                || self
                    .retry_batches
                    .iter()
                    .any(|((id, _), batches)| id == &owner && !batches.is_empty()))
    }

    pub fn ready(&self) -> bool {
        self.initial_load_settled() && !self.ingest_active()
    }

    fn active_layout(&self) -> String {
        let layout = composer::text_value(&self.values, LAYOUT, GRID);
        if self.layout_plugin(layout).is_some() {
            layout.into()
        } else {
            GRID.into()
        }
    }

    fn layout_plugin(&self, id: &str) -> Option<(&Plugin, &spatial_plugin_protocol::LayoutDecl)> {
        self.plugins
            .values()
            .filter(|plugin| plugin.enabled)
            .find_map(|plugin| {
                plugin
                    .manifest
                    .layouts
                    .iter()
                    .find(|decl| plugin.layout_id(&decl.id) == id)
                    .map(|decl| (plugin, decl))
            })
    }

    fn page_limit(&self) -> usize {
        if self.request.limit == 0 {
            MAX_PAGE
        } else {
            self.request.limit.min(MAX_PAGE)
        }
    }

    fn bindings(&self) -> ScoreBindings {
        let binding = |id| {
            let selected = composer::text_value(&self.values, id, "");
            (!selected.is_empty()).then(|| selected.to_owned())
        };
        ScoreBindings {
            highlight: binding(HIGHLIGHT),
            place: binding(PLACE),
            filters: self
                .known_scores
                .iter()
                .filter_map(|channel| {
                    let id = composer::filter_id(channel);
                    let parameter = composer::filter_value_id(channel);
                    let filter = match composer::text_value(&self.values, &id, "") {
                        "threshold" => ScoreFilter::Threshold(core_builtin::number(
                            &self.values,
                            &parameter,
                            0.0,
                        ) as f32),
                        "top" => ScoreFilter::Top(
                            core_builtin::number(&self.values, &parameter, 100.0)
                                .clamp(1.0, 100_000.0) as usize,
                        ),
                        _ => return None,
                    };
                    Some((channel.clone(), filter))
                })
                .collect(),
        }
    }

    fn current_plugin_controls(&self, plugin: &Plugin, submit: Option<&Submit>) -> ControlValues {
        let (mut controls, _) = strip_plugin_controls(&plugin.alias, &self.values, None);
        if let Some(submit) = submit {
            let (proposed, _) = strip_plugin_controls(&plugin.alias, &submit.changes, None);
            controls.extend(proposed);
        }
        if let Some(mut defaults) = self.plugin_control_defaults(plugin) {
            if matches!(&plugin.id, CanonicalPluginId::Builtin(name) if name == "dimensions") {
                // Displayed automatic axes must be recalculated as facets arrive.
                for axis in DIMENSIONS_AXES.into_iter().chain(["x", "y", "z"]) {
                    defaults.remove(axis);
                    if let Some(value) = controls.remove(axis) {
                        defaults.insert(axis.to_owned(), value);
                    }
                }
            }
            if matches!(&plugin.id, CanonicalPluginId::Builtin(name) if name == "shapes")
                && !controls.contains_key("shape")
            {
                defaults.remove("shape");
            }
            for (key, value) in controls {
                if let Some(current) = defaults.get_mut(&key) {
                    *current = value;
                }
            }
            defaults
        } else {
            controls
        }
    }

    fn plugin_control_defaults(&self, plugin: &Plugin) -> Option<ControlValues> {
        let key = plugin.id.to_string();
        let sections: Vec<_> = self
            .sections
            .iter()
            .filter(|((id, role), _)| {
                id == &key && (role.starts_with("enrich:") || role == &self.active_layout())
            })
            .flat_map(|(_, sections)| sections.iter().cloned())
            .collect();
        if sections.is_empty() {
            return None;
        }
        let value = serde_json::json!([{"kind": "sections", "id": "plugin", "sections": sections}]);
        let widgets = serde_json::from_value::<Vec<ControlWidget>>(value).ok()?;
        let panel = spatial_api::ControlPanel {
            widgets,
            ..Default::default()
        };
        let defaults: ControlValues = panel
            .walk()
            .into_iter()
            .filter_map(|(widget, _)| Some((widget.id().to_owned(), widget.value()?)))
            .collect();
        (!defaults.is_empty()).then_some(defaults)
    }

    fn poll_layout(&mut self) {
        let id = self.active_layout();
        let available = self
            .layout_plugin(&id)
            .is_some_and(|(plugin, _)| plugin.status == spatial_api::PluginStatus::Running);
        if self
            .pending_layout
            .as_ref()
            .is_some_and(|work| work.id != id || !available)
        {
            if let Some(submit) = self.pending_layout.take().and_then(|work| work.submit) {
                self.reject(
                    &submit,
                    "Layout changed before the submission completed".into(),
                    false,
                );
            }
            self.layout_attempt = None;
        }
        let mut cancelled = Vec::new();
        self.submits.retain(|submit| {
            let keep = submit
                .layout
                .as_ref()
                .is_none_or(|layout| layout == &id && available);
            if !keep {
                cancelled.push(submit.clone());
            }
            keep
        });
        for submit in cancelled {
            self.reject(
                &submit,
                "Layout changed before the submission completed".into(),
                false,
            );
        }
        let Some((plugin, decl)) = self.layout_plugin(&id).filter(|_| available) else {
            return;
        };
        let bindings = self.bindings();
        let submit_index = self
            .submits
            .iter()
            .position(|submit| submit.layout.as_deref() == Some(id.as_str()));
        let in_flight_submit = self
            .pending_layout
            .as_ref()
            .and_then(|work| work.submit.as_ref());
        let queued_submit = submit_index.and_then(|index| self.submits.get(index));
        let submit = in_flight_submit.or(queued_submit);
        let superseded_by_submit = in_flight_submit.is_none() && queued_submit.is_some();
        let view_controls = self.current_plugin_controls(plugin, submit);
        let place_score_channel = bindings.axis_channel(decl.score_axis);
        let owner = plugin.id.to_string();
        let catalog_complete = !self.discovery_active()
            && self.fetches.is_empty()
            && !self.layout_enrichment_active(plugin);
        let catalog_id = signature(&self.entries);
        let request_key = signature(&(
            &catalog_id,
            &id,
            &view_controls,
            &place_score_channel,
            self.request.offset,
            self.page_limit(),
            plugin.worker_gen,
            plugin.config_rev,
            &bindings.filters,
        ));
        if !superseded_by_submit
            && self
                .pending_layout
                .as_ref()
                .is_some_and(|work| work.request_key == request_key)
        {
            self.complete_layout();
            if self.pending_layout.is_none() {
                // Check for newer layout inputs before the worker can report completion.
                self.poll_layout();
            }
            return;
        }
        let mut source_warnings = BTreeMap::new();
        for (key, (origin, _)) in &self.source_specs {
            let count = self.sources.get(key).map_or(0, |work| work.warnings.len());
            *source_warnings.entry(origin.plugin_id.clone()).or_default() += count;
        }
        let request_inputs = (
            &request_key,
            &catalog_id,
            catalog_complete,
            &source_warnings,
            self.enrichment_layout_rev.get(&owner),
        );
        let dirty_key = signature(&(
            self.catalog.revision,
            &request_inputs,
            &bindings.filters,
            &self.values,
            &self.schemas,
        ));
        if !superseded_by_submit
            && self
                .layout_input_rev
                .as_ref()
                .is_some_and(|(observed, revision)| {
                    observed == &dirty_key && self.layout_attempt.as_ref() == Some(revision)
                })
        {
            self.complete_layout();
            return;
        }
        let items = self.catalog.ordered_items();
        let filtered = bindings.filter(&items);
        let eligible: Vec<_> = items
            .into_iter()
            .filter(|item| !filtered.contains_key(&item.id))
            .collect();
        let item_ids: Vec<_> = eligible.iter().map(|item| item.id).collect();
        let fixed = match &decl.facet_inputs {
            Some(LayoutFacetInputs::Fixed(keys)) => Some(keys.as_slice()),
            _ => None,
        };
        let dimensions =
            matches!(&plugin.id, CanonicalPluginId::Builtin(name) if name == "dimensions");
        // Dimensions groups epoch timestamps into local days and needs the exact value.
        // Other layouts keep the numeric_f32 encoding for compatibility with existing workers.
        let (facet_columns, attachments) =
            layout_columns(&eligible, &self.schemas, fixed, dimensions);
        // Dimensions reports coordinate counts for every selectable facet.
        let facet_inputs = decl.facet_inputs.as_ref().filter(|_| !dimensions);
        let facets_revision = layout_facets_revision(
            &facet_columns,
            &attachments,
            facet_inputs,
            &view_controls,
            place_score_channel.as_deref(),
        );
        let signature = signature(&(
            &request_inputs,
            &bindings.filters,
            &item_ids,
            facets_revision,
        ));
        let layout_input_rev = Some((dirty_key, signature.clone()));
        if !superseded_by_submit && self.layout_attempt.as_ref() == Some(&signature) {
            self.layout_input_rev = layout_input_rev;
            self.complete_layout();
            return;
        }
        let (_, activated) = strip_plugin_controls(
            &plugin.alias,
            &self.values,
            submit.map(|submit| submit.activated.as_str()),
        );
        let params = LayoutProjectParams {
            layout_id: decl.id.clone(),
            item_ids,
            catalog_id,
            session: self.session,
            catalog_complete,
            source_warnings,
            facet_columns,
            control_values: view_controls,
            activated,
            offset: self.request.offset,
            limit: self.page_limit(),
            place_score_channel,
        };
        let plugin_id = plugin.id.to_string();
        let submit = self
            .pending_layout
            .take()
            .and_then(|pending| pending.submit)
            .or_else(|| submit_index.and_then(|index| self.submits.remove(index)));
        let call = self.supervisor.call_with(
            &plugin_id,
            LAYOUT_PROJECT,
            &params,
            CallOptions {
                timeout: JOB_TIMEOUT,
                attachments,
                grants: Vec::new(),
            },
        );
        self.layout_input_rev = layout_input_rev;
        self.layout_attempt = Some(signature.clone());
        self.failed_layout = None;
        match call {
            Ok(call) => {
                self.pending_layout = Some(LayoutWork {
                    id,
                    catalog_id: params.catalog_id,
                    signature,
                    request_key,
                    call,
                    submit,
                })
            }
            Err(error) => self.fail_layout(id, signature, submit, error.to_string(), false),
        }
    }

    fn complete_layout(&mut self) {
        let Some(mut pending) = self.pending_layout.take() else {
            return;
        };
        match pending.call.try_result::<LayoutProjectResult>() {
            Some(Ok(result)) => self.handle_layout_result(pending, result),
            Some(Err(error)) => self.fail_layout(
                pending.id,
                pending.signature,
                pending.submit,
                error.to_string(),
                false,
            ),
            None => self.pending_layout = Some(pending),
        }
    }

    fn fail_layout(
        &mut self,
        id: String,
        signature: String,
        submit: Option<Submit>,
        reason: String,
        clear_drafts: bool,
    ) {
        self.failed_layout = Some((id, signature));
        if let Some(submit) = submit {
            self.reject(&submit, reason, clear_drafts);
        }
    }

    fn record_layout_diagnostics(
        &mut self,
        id: &str,
        catalog_id: &str,
        result: &mut LayoutProjectResult,
    ) {
        if let Some(previous) = self
            .layouts
            .get_mut(id)
            .filter(|cached| cached.catalog_id == catalog_id)
            .map(|cached| &mut cached.result)
        {
            previous
                .stats
                .retain(|stat| !result.stats.iter().any(|new| new.label == stat.label));
            previous.stats.append(&mut result.stats);
            return;
        }
        let sections = std::mem::take(&mut result.sections);
        if !sections.is_empty() {
            if let Some((plugin, _)) = self.layout_plugin(id) {
                self.sections
                    .insert((plugin.id.to_string(), id.to_owned()), sections.clone());
            }
        }
        if result.stats.is_empty() && sections.is_empty() {
            self.layouts.remove(id);
            return;
        }
        self.layouts.insert(
            id.into(),
            CachedLayout {
                catalog_id: catalog_id.into(),
                result: LayoutProjectResult {
                    stats: std::mem::take(&mut result.stats),
                    sections,
                    layout_hint: result.layout_hint,
                    score_axis: result.score_axis,
                    ..Default::default()
                },
            },
        );
    }

    fn handle_layout_result(&mut self, pending: LayoutWork, mut result: LayoutProjectResult) {
        if let Some(reason) = result.error.take() {
            self.record_layout_diagnostics(&pending.id, &pending.catalog_id, &mut result);
            self.fail_layout(
                pending.id,
                pending.signature,
                pending.submit,
                reason,
                result.clear_drafts,
            );
            return;
        }
        if let Some(submit) = &pending.submit {
            self.accept(submit);
        }
        let id = self
            .layout_plugin(&pending.id)
            .map(|(plugin, _)| plugin.id.to_string());
        if let Some(plugin_id) = id {
            self.sections
                .insert((plugin_id, pending.id.clone()), result.sections.clone());
            if let Some((plugin, _)) = self.layout_plugin(&pending.id) {
                let view = self
                    .panel(&pending.id, &result, result.score_axis)
                    .ok()
                    .map(|panel| {
                        let prefix = format!("{}::", plugin.alias);
                        panel
                            .typed
                            .walk()
                            .into_iter()
                            .filter_map(|(widget, _)| {
                                let id = widget.id();
                                (id.starts_with(&prefix)
                                    && widget.value().is_some()
                                    && matches!(
                                        widget.own_persist(),
                                        ControlPersist::View | ControlPersist::Auto
                                    ))
                                .then_some(id.to_owned())
                            })
                            .collect()
                    });
                if let Some(view) = view {
                    self.supervisor.view_controls(&pending.id, view);
                }
            }
        }
        self.layout_attempt = Some(pending.signature);
        self.failed_layout = None;
        self.layouts.insert(
            pending.id,
            CachedLayout {
                catalog_id: pending.catalog_id,
                result,
            },
        );
    }

    fn accept(&mut self, submit: &Submit) {
        self.values.extend(submit.changes.clone());
        self.applied_submit = self.applied_submit.max(submit.seq);
    }

    fn reject(&mut self, submit: &Submit, reason: String, clear_drafts: bool) {
        let rejection = Rejection {
            submit_seq: submit.seq,
            section: submit.section.clone(),
            message: reason,
            clear_drafts,
        };
        if submit.seq != 0 {
            self.deferred_rejections.push_back(rejection.clone());
        }
        self.rejection = Some(rejection);
    }

    fn poll_fetches(&mut self) {
        let completed: Vec<_> = self
            .fetches
            .iter_mut()
            .filter_map(|(id, fetch)| {
                fetch
                    .call
                    .try_result::<MediaFetchResult>()
                    .map(|result| (*id, result))
            })
            .collect();
        for (id, result) in completed {
            let fetch = self.fetches.remove(&id).expect("completed fetch");
            let Ok(output) = result else { continue };
            if self
                .plugins
                .get(&fetch.origin.plugin_id)
                .is_none_or(|plugin| plugin.worker_gen != fetch.generation)
                || self
                    .catalog
                    .item(id.0)
                    .is_none_or(|item| item.item_rev != fetch.item_rev)
            {
                continue;
            }
            let path = Path::new(&output.path);
            if !self.approved_representation(path, Some(&fetch.origin)) {
                continue;
            }
            let Ok(stamp) = core_builtin::file_stamp(path) else {
                continue;
            };
            let repr = Representation {
                access: RepresentationAccess::FilePath { path: output.path },
                mime: output.mime,
                stamp: Some(stamp),
                ..fetch.repr
            };
            self.catalog.add_fetched(&fetch.origin, &fetch.key, repr);
        }
    }

    fn fetch(&mut self, id: u64, index: usize) {
        let Some(item) = self.catalog.item(id) else {
            return;
        };
        let representations = item.representations();
        let Some((Some(origin), Some(local_key), repr)) = representations.get(index).copied()
        else {
            return;
        };
        let RepresentationAccess::PluginStream { handle } = &repr.access else {
            return;
        };
        let Some(plugin) = self.plugins.get(&origin.plugin_id) else {
            return;
        };
        let generation = plugin.worker_gen;
        let key = (id, index);
        let digest = signature(&(id, item.item_rev, generation, index));
        if self.fetches.contains_key(&key) || self.fetch_attempted.get(&key) == Some(&digest) {
            return;
        }
        let params = MediaFetchParams {
            item_key: local_key.clone(),
            handle: handle.clone(),
            role: repr.role,
            mime: repr.mime.clone(),
        };
        if let Ok(call) =
            self.supervisor
                .call(&origin.plugin_id, MEDIA_FETCH, &params, ENRICH_TIMEOUT)
        {
            self.fetch_attempted.insert(key, digest);
            self.fetches.insert(
                key,
                Fetch {
                    call,
                    origin: origin.clone(),
                    key: local_key.clone(),
                    repr: repr.clone(),
                    generation,
                    item_rev: item.item_rev,
                },
            );
        }
    }

    fn poll_enrichers(&mut self) {
        let complete: Vec<_> = self
            .enrichment
            .iter_mut()
            .filter_map(|(key, work)| {
                work.call
                    .try_result::<EnrichBatchResult>()
                    .map(|result| (key.clone(), result))
            })
            .collect();
        for (key, result) in complete {
            let work = self.enrichment.remove(&key).expect("completed batch");
            self.finish_enrichment(&key, work, result);
        }
        let plugins: Vec<_> = self
            .plugins
            .values()
            .filter(|plugin| plugin.enabled && plugin.status == spatial_api::PluginStatus::Running)
            .cloned()
            .collect();
        for plugin in &plugins {
            for decl in &plugin.manifest.enrichers {
                self.start_enrichment(plugin, decl);
            }
        }
    }

    fn start_enrichment(&mut self, plugin: &Plugin, decl: &EnricherDecl) {
        let enricher = enricher(plugin, decl);
        let key = (plugin.id.to_string(), enricher.clone());
        if self.enrichment.contains_key(&key) {
            return;
        }
        let ids = self
            .retry_batches
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| self.catalog.items().map(|item| item.id).collect());
        let request_id = self.supervisor.id();
        let accepts_submit = !self
            .enrichment
            .iter()
            .any(|((owner, _), work)| owner == &key.0 && work.submit.is_some());
        let submit_index = accepts_submit
            .then(|| {
                self.submits.iter().position(|submit| {
                    submit.layout.is_none()
                        && submit.alias == plugin.alias.as_str()
                        && (self
                            .sections
                            .get(&(key.0.clone(), format!("enrich:{}", decl.id)))
                            .is_some_and(|sections| {
                                sections.iter().any(|section| {
                                    section["id"].as_str().is_some_and(|local| {
                                        submit.section == format!("{}::{local}", plugin.alias)
                                    })
                                })
                            }))
                })
            })
            .flatten();
        let submit = submit_index.and_then(|index| self.submits.get(index));
        let controls = self.enrich_controls(plugin, submit);
        let now = Instant::now();
        let mut grants = Vec::new();
        let mut fences = BTreeMap::new();
        let mut batch = Vec::new();
        let mut fetches = Vec::new();
        let mut unavailable = Vec::new();
        for id in ids {
            if batch.len() >= BATCH_SIZE {
                break;
            }
            let retry_key = (key.0.clone(), enricher.clone(), id);
            if let Some(retry) = self.pending_retry.get(&retry_key) {
                if now < retry.due {
                    continue;
                }
                self.pending_retry.remove(&retry_key);
                self.catalog.clear_pending(id, &enricher);
            }
            let Some(item) = self.catalog.item(id) else {
                continue;
            };
            let (gen, poison_gen) = input_gens(plugin, decl, &enricher, item, &controls);
            let pending = |index, stamp| Fence {
                request_id,
                gen: gen.clone(),
                repr_index: index,
                stamp,
            };
            let facets = item.facets_without(Some(&enricher));
            if self.poisoned.get(&(enricher.clone(), id)) == Some(&poison_gen) {
                unavailable.push((id, pending(usize::MAX, None), poison_state()));
                continue;
            }
            if decl
                .requires_facets
                .iter()
                .any(|key| !facets.contains_key(key))
            {
                unavailable.push((
                    id,
                    pending(usize::MAX, None),
                    EnricherItemState::NotApplicable {
                        reason: "Missing prerequisite facets".into(),
                    },
                ));
                continue;
            }
            let index = match item.select(&decl.accepts, &enricher) {
                SelectorMatch::Direct(index) => index,
                SelectorMatch::NeedsFetch(index) => {
                    fetches.push((id, index));
                    unavailable.push((id, pending(usize::MAX, None), EnricherItemState::Pending));
                    continue;
                }
                SelectorMatch::None => {
                    unavailable.push((
                        id,
                        pending(usize::MAX, None),
                        EnricherItemState::NotApplicable {
                            reason: "No supported representation".into(),
                        },
                    ));
                    continue;
                }
            };
            let Some((owner, _, repr)) = item.representations().get(index).copied() else {
                continue;
            };
            let Some(fence) = self.enrich_fence(id, &enricher, pending(index, repr.stamp.clone()))
            else {
                continue;
            };
            let read_path = match &repr.access {
                RepresentationAccess::FilePath { path } => Some(PathBuf::from(path)),
                _ => None,
            };
            let Some(input) = item.enrich_input(&fence, &enricher) else {
                continue;
            };
            if let Some(path) = read_path {
                let mut roots = self.representation_roots(owner);
                if owner.is_none() {
                    roots.push(plugin.data_dir.clone());
                }
                // The wire item contains exactly one selected representation.
                grants.push(ReadGrant {
                    item_id: id,
                    repr_index: 0,
                    path,
                    mime: input.repr.mime.clone(),
                    stamp: fence.stamp.clone(),
                    roots: Arc::new(roots),
                    source_roots: owner
                        .map(|origin| (self.source_read_roots.clone(), origin.plugin_id.clone())),
                });
            }
            if self.catalog.begin(id, &enricher, fence.clone()) {
                fences.insert(id, (fence, poison_gen));
                batch.push(input);
            }
        }
        for (id, index) in fetches {
            self.fetch(id, index);
        }
        for (id, fence, state) in unavailable {
            if self.catalog.begin(id, &enricher, fence.clone())
                && state != EnricherItemState::Pending
            {
                self.catalog
                    .settle(&enricher, failure_output(id, &fence, state));
            }
        }
        let announcement = (
            key.0.clone(),
            decl.id.clone(),
            plugin.worker_gen,
            plugin.config_rev,
        );
        if batch.is_empty() && submit_index.is_none() && self.announced.contains(&announcement) {
            return;
        }
        let params = EnrichBatchParams {
            enricher_id: decl.id.clone(),
            request_id,
            session: self.session,
            items: batch,
            control_values: controls,
        };
        match self.supervisor.call_with(
            &key.0,
            ENRICH_BATCH,
            &params,
            CallOptions {
                timeout: ENRICH_TIMEOUT,
                grants,
                attachments: Vec::new(),
            },
        ) {
            Ok(call) => {
                self.announced.insert(announcement);
                let submit = submit_index.and_then(|index| self.submits.remove(index));
                self.enrichment.insert(
                    key,
                    EnrichWork {
                        call,
                        fences,
                        generation: plugin.worker_gen,
                        submit,
                    },
                );
            }
            Err(error) => {
                for (id, (fence, _)) in fences {
                    self.catalog.settle(
                        &enricher,
                        failure_output(
                            id,
                            &fence,
                            EnricherItemState::Failed {
                                reason: error.to_string(),
                            },
                        ),
                    );
                }
            }
        }
    }

    fn enrich_controls(&self, plugin: &Plugin, submit: Option<&Submit>) -> ControlValues {
        let mut controls = self.current_plugin_controls(plugin, submit);
        if !self.catalog.roots.is_empty() && !controls.contains_key("roots") {
            let roots = self
                .catalog
                .roots
                .iter()
                .map(|root| root.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            controls.insert("roots".into(), ControlValue::Text(roots));
        }
        controls
    }

    fn enrich_fence(&self, id: u64, enricher: &Enricher, mut fence: Fence) -> Option<Fence> {
        let item = self.catalog.item(id)?;
        let (_, _, repr) = *item.representations().get(fence.repr_index)?;
        if let RepresentationAccess::FilePath { path } = &repr.access {
            let current = core_builtin::file_stamp(Path::new(path)).ok()?;
            if matches!(
                &repr.stamp,
                Some(spatial_plugin_protocol::ContentStamp::File { .. })
            ) && repr.stamp.as_ref() != Some(&current)
            {
                return None;
            }
            fence.stamp = Some(current);
        }
        if item.has_generation(enricher, &fence.gen) {
            return None;
        }
        Some(fence)
    }

    fn finish_enrichment(
        &mut self,
        key: &(String, Enricher),
        work: EnrichWork,
        result: std::result::Result<EnrichBatchResult, Failure>,
    ) {
        let (plugin_id, enricher) = key;
        match result {
            Ok(result) => {
                let current = self
                    .plugins
                    .get(plugin_id)
                    .and_then(|plugin| {
                        (plugin.worker_gen == work.generation && plugin.enabled).then_some(plugin)
                    })
                    .and_then(|plugin| {
                        plugin
                            .manifest
                            .enrichers
                            .iter()
                            .find(|decl| decl.id == enricher.id)
                            .map(|decl| (plugin, decl))
                    });
                let Some((plugin, decl)) = current else {
                    if let Some(submit) = work.submit {
                        self.reject(&submit, "Plugin became unavailable".into(), false);
                    }
                    return;
                };
                let controls = self.enrich_controls(plugin, work.submit.as_ref());
                let mut remaining = work.fences;
                for output in result.results {
                    let id = output.item_id;
                    let Some((fence, _)) = remaining.get(&id) else {
                        continue;
                    };
                    let Some(item) = self.catalog.item(id) else {
                        continue;
                    };
                    if input_gens(plugin, decl, enricher, item, &controls).0 != fence.gen {
                        continue;
                    }
                    if output.state == Some(EnricherItemState::Pending)
                        && output.request_id == fence.request_id
                        && output.gen == fence.gen
                    {
                        remaining.remove(&id);
                        self.pending_retry.insert(
                            (plugin_id.clone(), enricher.clone(), id),
                            PendingRetry {
                                due: Instant::now() + PENDING_RETRY_DELAY,
                                background: output.background_pending,
                            },
                        );
                        continue;
                    }
                    let scores: Vec<_> = output
                        .scores
                        .keys()
                        .map(|name| format!("score:{}:{name}", enricher.alias))
                        .collect();
                    if self.catalog.settle(enricher, output) {
                        *self
                            .enrichment_layout_rev
                            .entry(plugin_id.clone())
                            .or_default() += 1;
                        remaining.remove(&id);
                        self.pending_retry
                            .remove(&(plugin_id.clone(), enricher.clone(), id));
                        self.known_scores.extend(scores);
                    }
                }
                for (id, (fence, _)) in remaining {
                    self.catalog.requeue(id, enricher, &fence);
                }
                self.sections.insert(
                    (plugin_id.clone(), format!("enrich:{}", enricher.id)),
                    result.sections,
                );
                for mut schema in result.facet_schemas {
                    schema.key = qualify(&enricher.alias, &schema.key);
                    self.schemas.insert(schema.key.clone(), schema);
                }
                if let Some(submit) = work.submit {
                    self.accept(&submit);
                }
            }
            Err(Failure::Crashed {
                attributed: true, ..
            }) if !work.fences.is_empty() => {
                let mut ids: Vec<_> = work.fences.keys().copied().collect();
                if ids.len() == 1 {
                    let id = ids[0];
                    let (fence, poison_gen) = &work.fences[&id];
                    self.poisoned
                        .insert((enricher.clone(), id), poison_gen.clone());
                    self.catalog
                        .settle(enricher, failure_output(id, fence, poison_state()));
                } else {
                    let second = ids.split_off(ids.len() / 2);
                    let retries = self.retry_batches.entry(key.clone()).or_default();
                    retries.push_front(second);
                    retries.push_front(ids);
                    for (id, (fence, _)) in work.fences {
                        self.catalog.requeue(id, enricher, &fence);
                    }
                }
                if let Some(submit) = work.submit {
                    self.submits.push_front(submit);
                }
            }
            Err(Failure::Rejected(reason) | Failure::MethodNotFound(reason)) => {
                for (id, (fence, _)) in work.fences {
                    self.catalog.settle(
                        enricher,
                        failure_output(
                            id,
                            &fence,
                            EnricherItemState::Failed {
                                reason: reason.clone(),
                            },
                        ),
                    );
                }
                if let Some(submit) = work.submit {
                    self.reject(&submit, reason, false);
                }
            }
            Err(_) => {
                for (id, (fence, _)) in work.fences {
                    self.catalog.requeue(id, enricher, &fence);
                }
                if let Some(submit) = work.submit {
                    self.reject(&submit, "Plugin became unavailable".into(), false);
                }
            }
        }
    }

    pub fn is_new_submit(&self, seq: u64) -> bool {
        seq > self.last_submit
    }

    fn unresolved_submits(&self) -> impl Iterator<Item = u64> + '_ {
        self.submits
            .iter()
            .chain(
                self.pending_layout
                    .iter()
                    .filter_map(|work| work.submit.as_ref()),
            )
            .chain(
                self.enrichment
                    .values()
                    .filter_map(|work| work.submit.as_ref()),
            )
            .map(|submit| submit.seq)
            .filter(|&seq| seq != 0)
    }

    pub fn pending_submit_count(&self) -> usize {
        self.unresolved_submits().count() + self.deferred_rejections.len()
    }

    pub fn published_submit(&self) -> u64 {
        self.unresolved_submits()
            .map(|seq| seq - 1)
            .fold(self.applied_submit, u64::min)
    }

    pub fn scene(&self) -> Result<Scene> {
        let requested = self.active_layout();
        let active = if self.layouts.contains_key(&requested) {
            requested
        } else {
            GRID.into()
        };
        let bindings = self.bindings();
        let items = self.catalog.ordered_items();
        let reasons = bindings.filter(&items);
        let eligible: Vec<_> = items
            .iter()
            .filter(|item| !reasons.contains_key(&item.id))
            .map(|item| item.id)
            .collect();
        let offset = self.request.offset;
        let limit = self.page_limit();
        let grid = core_builtin::grid(&eligible, &self.values, 0);
        let frame = self
            .layouts
            .get(&active)
            .map_or(&grid, |cached| &cached.result);
        let using_grid = active == GRID;
        let score_policy = if using_grid {
            ScoreAxisPolicy::ZOverride
        } else {
            frame.score_axis
        };
        let hidden = composer::text_value(&self.values, UNMAPPED, "dock") == "hide";
        let mut dock = BTreeMap::<String, Vec<&Item>>::new();
        let mut points = Vec::new();
        let placed: BTreeSet<_> = frame.points.iter().map(|point| point.item_id).collect();
        let mut represented = BTreeSet::new();
        let layout_scores = frame.scores.as_ref();
        let layout_excludes = |id: &u64| {
            frame.excluded_ids.contains(id)
                || layout_scores
                    .is_some_and(|scores| scores.filters && !scores.values.contains_key(id))
        };
        let visible_eligible = eligible.iter().filter(|id| !layout_excludes(id)).count();
        let visible_total = items
            .iter()
            .filter(|item| !layout_excludes(&item.id))
            .count();
        let synthetic: Vec<_> = {
            let mut keys = BTreeSet::new();
            frame
                .synthetic_points
                .iter()
                .filter(|point| {
                    point
                        .point_key
                        .as_deref()
                        .is_some_and(|key| key.starts_with("__") && keys.insert(key))
                        && point.position.iter().all(|value| value.is_finite())
                })
                .take(limit)
                .cloned()
                .collect()
        };
        let available = limit - synthetic.len();
        let project_point = |item: &Item, layout: &spatial_plugin_protocol::LayoutPointOutput| {
            let mut point = self
                .catalog
                .point(item, layout, bindings.highlight.as_deref());
            if let Some(scores) = layout_scores {
                let score = scores
                    .values
                    .get(&item.id)
                    .filter(|score| score.score.is_finite());
                point.score = score.map(|score| score.score);
                point.score_detail = score.and_then(|score| score.detail.clone());
            }
            point
        };
        let layout_places = layout_scores.is_some_and(|scores| scores.places);
        let mut positions = frame.points.iter().filter(|position| {
            position.position.iter().all(|value| value.is_finite())
                && !layout_excludes(&position.item_id)
                && !reasons.contains_key(&position.item_id)
                && self.catalog.item(position.item_id).is_some()
        });
        let visible: Vec<_> = if using_grid {
            positions.by_ref().skip(offset).take(available).collect()
        } else {
            positions.take(available).collect()
        };
        for position in visible {
            if !represented.insert(position.item_id) {
                continue;
            }
            if let Some(item) = self.catalog.item(position.item_id) {
                let mut position = position.clone();
                if !layout_places {
                    bindings.place(item, &mut position, score_policy);
                }
                points.push(project_point(item, &position));
            }
        }
        for item in items {
            if layout_excludes(&item.id) {
                continue;
            }
            let reason = reasons
                .get(&item.id)
                .cloned()
                .or_else(|| frame.unmapped_reasons.get(&item.id).cloned())
                .or_else(|| {
                    (!placed.contains(&item.id) && offset == 0 && visible_eligible <= limit)
                        .then(|| "Waiting for layout".into())
                });
            if let Some(reason) = reason {
                dock.entry(reason).or_default().push(item);
            }
        }
        let dock_total: usize = dock.values().map(Vec::len).sum();
        if !hidden {
            let skip_dock =
                offset.saturating_sub(visible_total.saturating_sub(dock_total) + synthetic.len());
            let remaining = available.saturating_sub(points.len());
            let dock_min = points
                .iter()
                .map(|point| point.position[1])
                .reduce(f32::min)
                .unwrap_or(0.0)
                - 3.0;
            points.extend(
                dock.iter()
                    .enumerate()
                    .flat_map(|(index, (reason, items))| {
                        items
                            .iter()
                            .enumerate()
                            .map(move |(slot, item)| (index, reason, slot, *item))
                    })
                    .skip(skip_dock)
                    .take(remaining)
                    .map(|(index, reason, slot, item)| {
                        let mut position = dock_point(item.id, reason, index as u32);
                        position.position = [slot as f32, dock_min - index as f32 * 1.2, 0.0];
                        let group = position.group.as_mut().expect("dock group");
                        group.offset = [slot as f32, 0.0, 0.0];
                        project_point(item, &position)
                    }),
            );
        }
        points.extend(synthetic);
        let panel = self.panel(&active, frame, score_policy)?;
        let view_values = panel
            .typed
            .walk()
            .into_iter()
            .filter_map(|(widget, _)| {
                let id = widget.id();
                let include = widget.own_persist() == ControlPersist::View
                    || (widget.own_persist() == ControlPersist::Auto
                        && active
                            .split_once("::")
                            .is_some_and(|(alias, _)| id.starts_with(&format!("{alias}::"))));
                include
                    .then(|| {
                        self.values
                            .get(id)
                            .cloned()
                            .or_else(|| widget.value())
                            .map(|value| (id.into(), value))
                    })
                    .flatten()
            })
            .collect();
        let mut axis_labels = frame.axis_labels.clone();
        let mut axis_pole_labels = frame.axis_pole_labels.clone();
        if score_policy == ScoreAxisPolicy::ZOverride && !layout_places {
            if let Some(channel) = &bindings.place {
                axis_labels[2] = Some(channel.clone());
                if let Some(labels) = &mut axis_pole_labels {
                    labels[2] = None;
                }
            }
        }
        Ok(Scene {
            complete: self.initial_load_settled(),
            frame: format!("{active}:{}", frame.frame_id),
            page: ProjectionPage {
                axis_labels,
                axis_pole_labels,
                score_label: layout_scores
                    .map(|scores| scores.label.clone())
                    .or(bindings.highlight),
                cap_table: self.catalog.caps().to_vec(),
                offset,
                limit,
                total: visible_total.saturating_sub(if hidden { dock_total } else { 0 }),
                points,
            },
            panel,
            view_key: ViewKeyInput {
                sources: self.entries.clone(),
                layout_id: active,
                view_values,
            },
            submit_seq: self.published_submit(),
            roots: self
                .catalog
                .roots
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        })
    }

    fn panel(
        &self,
        active: &str,
        frame: &LayoutProjectResult,
        score_policy: ScoreAxisPolicy,
    ) -> Result<Panel> {
        let layouts = std::iter::once((GRID.into(), "Grid".into()))
            .chain(
                self.plugins
                    .values()
                    .filter(|plugin| plugin.enabled)
                    .flat_map(|plugin| {
                        plugin
                            .manifest
                            .layouts
                            .iter()
                            .map(|layout| (plugin.layout_id(&layout.id), layout.label.clone()))
                    }),
            )
            .collect();
        let mut plugins = Vec::new();
        for (id, plugin) in &self.plugins {
            let status = composer::status(&plugin.alias, plugin.status, plugin.message.as_deref());
            if !plugin.enabled && status.is_none() {
                continue;
            }
            let mut sections = Vec::new();
            let mut stats = Vec::new();
            for ((owner, role), raw) in &self.sections {
                if owner != id {
                    continue;
                }
                if role.starts_with("enrich:") || role == active {
                    sections.extend(raw.iter().cloned());
                }
            }
            for (layout, last) in &self.layouts {
                if layout != active && layout.starts_with(&format!("{}::", plugin.alias)) {
                    stats.extend(last.result.stats.iter().cloned());
                }
            }
            let mut input = PluginSectionInput {
                alias: plugin.alias.clone(),
                sections,
                submit_rejection: None,
                status,
                extra_stats: stats,
            };
            let check = spatial_plugin_protocol::compose_plugin_sections(
                String::new(),
                String::new(),
                Default::default(),
                Vec::new(),
                Vec::new(),
                vec![input.clone()],
                None,
                false,
            );
            if let Err(error) = check {
                input.sections.clear();
                input.status = composer::status(
                    &plugin.alias,
                    spatial_api::PluginStatus::Error,
                    Some(&error.to_string()),
                );
            }
            plugins.push(input);
        }
        Ok(composer::compose(PanelInput {
            layouts: &layouts,
            active_layout: active,
            frame,
            score_policy,
            scores: &self.known_scores,
            values: &self.values,
            plugins,
            rejection: self.rejection.as_ref(),
        })?)
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.source_read_roots
            .write()
            .expect("source roots")
            .clear();
        self.scan = None;
        self.supervisor.unsubscribe(self.session);
    }
}

fn source_progress(
    notices: &mut BTreeMap<(usize, &'static str), Value>,
    origin: &Origin,
    count: usize,
    message: String,
) {
    source_notice(notices, origin, "progress", message);
    notices
        .get_mut(&(origin.order, "progress"))
        .expect("progress recorded")["count"] = json!(count);
}

fn source_notice(
    notices: &mut BTreeMap<(usize, &'static str), Value>,
    origin: &Origin,
    kind: &'static str,
    message: String,
) {
    notices.insert((origin.order, kind), json!({
        "kind": kind, "source": format!("{}:{}", origin.alias, origin.order), "message": message,
    }));
}

fn enricher(plugin: &Plugin, decl: &EnricherDecl) -> Enricher {
    Enricher {
        alias: plugin.alias.to_string(),
        id: decl.id.clone(),
        priority: decl.priority,
    }
}

fn input_gens(
    plugin: &Plugin,
    decl: &EnricherDecl,
    enricher: &Enricher,
    item: &Item,
    controls: &ControlValues,
) -> (String, String) {
    let facets = item.facets_without(Some(enricher));
    let facets: Vec<_> = decl
        .requires_facets
        .iter()
        .map(|key| {
            let revision = if decl.provides.contains(key) {
                0
            } else {
                item.facet_revision(key)
            };
            (key, facets.get(key), revision)
        })
        .collect();
    let selected = match item.select(&decl.accepts, enricher) {
        SelectorMatch::Direct(index) | SelectorMatch::NeedsFetch(index) => item
            .representations()
            .get(index)
            .map(|(_, _, repr)| (*repr).clone()),
        SelectorMatch::None => None,
    };
    let upstream = (facets, selected);
    (
        generation(
            plugin.worker_gen,
            plugin.config_rev,
            controls,
            &upstream,
            item.item_rev,
        ),
        generation(0, plugin.config_rev, controls, &upstream, item.item_rev),
    )
}

fn poison_state() -> EnricherItemState {
    EnricherItemState::Failed {
        reason: "plugin crashed on this item".into(),
    }
}

fn failure_output(id: u64, fence: &Fence, state: EnricherItemState) -> EnrichItemOutput {
    EnrichItemOutput {
        item_id: id,
        request_id: fence.request_id,
        gen: fence.gen.clone(),
        attributes: BTreeMap::new(),
        scores: BTreeMap::new(),
        representations: Vec::new(),
        state: Some(state),
        background_pending: false,
    }
}

fn layout_facets_revision(
    columns: &[FacetColumn],
    attachments: &Attachments,
    inputs: Option<&LayoutFacetInputs>,
    controls: &ControlValues,
    place_score_channel: Option<&str>,
) -> String {
    let selected = match inputs {
        Some(LayoutFacetInputs::Axes {
            controls: axes,
            dependencies,
        }) => {
            let mut selected = BTreeSet::new();
            for axis in axes
                .iter()
                .filter_map(|id| controls.get(id))
                .filter_map(|value| match value {
                    ControlValue::Text(key) => Some(key.as_str()),
                    _ => None,
                })
                .chain(place_score_channel)
            {
                selected.insert(axis);
                if let Some(keys) = dependencies.get(axis) {
                    selected.extend(keys.iter().map(String::as_str));
                }
            }
            Some(selected)
        }
        _ => None,
    };
    let mut hash = Sha256::new();
    for column in columns {
        let (key, name, attachment_id, numeric) = match column {
            FacetColumn::NumericF32 {
                key,
                display_name,
                attachment_id,
                ..
            }
            | FacetColumn::NumericF64 {
                key,
                display_name,
                attachment_id,
                ..
            } => (key, display_name, Some(*attachment_id), true),
            FacetColumn::Categorical {
                key,
                display_name,
                codes_attachment_id,
                ..
            } => (key, display_name, Some(*codes_attachment_id), false),
            FacetColumn::CategoricalInline {
                key, display_name, ..
            } => (key, display_name, None, false),
        };
        hash.update(serde_json::to_vec(&(key, name, numeric)).expect("serializable column header"));
        if selected.as_ref().is_none_or(|axes| {
            axes.contains(key.as_str())
                || axes.iter().any(|axis| {
                    axis.strip_prefix("std.url_")
                        .or_else(|| axis.strip_prefix("url-catalog."))
                        .is_some_and(|suffix| {
                            key.rsplit_once('.').is_some_and(|(_, name)| name == suffix)
                        })
                })
        }) {
            hash.update(serde_json::to_vec(column).expect("serializable column"));
            if let Some(id) = attachment_id {
                hash.update(Sha256::digest(&attachments[id as usize].1));
            }
        }
    }
    hex::encode(hash.finalize())
}

fn signature(value: &impl Serialize) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(value).expect("serializable request inputs"),
    ))
}

fn valid_value(widget: &ControlWidget, value: &ControlValue) -> bool {
    match (widget, value) {
        (
            ControlWidget::Select { options, .. } | ControlWidget::Segmented { options, .. },
            ControlValue::Text(value),
        ) => options.iter().any(|option| option.value == *value),
        (
            ControlWidget::Slider {
                minimum, maximum, ..
            },
            ControlValue::Number(value),
        ) => value.is_finite() && minimum <= value && value <= maximum,
        _ => widget.value().is_some_and(|default| {
            std::mem::discriminant(&default) == std::mem::discriminant(value)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_rpc_diagnostics_preserve_the_last_good_projection() {
        let scratch = tempfile::tempdir().unwrap();
        let bundled = scratch.path().join("plugins");
        let plugin = bundled.join("fixture");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("spatial-plugin.toml"),
            r#"
schema_version = 1
id = "fixture"
version = "1.0.0"
host_api = "^1"
runtime = "rust"
entry = "fixture"

[[layouts]]
id = "example"
label = "Example"
"#,
        )
        .unwrap();
        let supervisor = Supervisor::start(scratch.path(), Some(&bundled), &[]).unwrap();
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().into(),
            ProjectionRequest::new(10),
            Identities::default(),
        );
        let id = "fixture::example";
        assert!(pipeline.layout_plugin(id).is_some());
        let frame = LayoutProjectResult {
            frame_id: "last good".into(),
            axis_labels: [Some("good axis".into()), None, None],
            points: vec![spatial_plugin_protocol::LayoutPointOutput {
                item_id: 1,
                position: [1.0, 2.0, 3.0],
                group: None,
                coordinate_labels: [None, None, None],
                mutable_position: false,
            }],
            ..Default::default()
        };
        pipeline.layouts.insert(
            id.into(),
            CachedLayout {
                catalog_id: "original".into(),
                result: frame.clone(),
            },
        );
        let mut failed = LayoutProjectResult {
            stats: vec![spatial_api::StatLine {
                label: "Text embeddings".into(),
                value: "Inference failed".into(),
            }],
            ..Default::default()
        };
        pipeline.record_layout_diagnostics(id, "original", &mut failed.clone());
        let mut retained = pipeline.layouts[id].result.clone();
        assert_eq!(retained.stats.pop().unwrap().value, "Inference failed");
        assert_eq!(retained, frame);

        let plugin_and_layout = ("builtin:fixture".to_owned(), id.to_owned());
        pipeline.sections.insert(
            plugin_and_layout.clone(),
            vec![json!({"id": "kept-controls"})],
        );
        pipeline.record_layout_diagnostics(id, "empty", &mut failed.clone());
        assert_eq!(
            pipeline.sections[&plugin_and_layout],
            [json!({"id": "kept-controls"})]
        );

        failed.sections.push(json!({"id": "new-controls"}));
        pipeline.record_layout_diagnostics(id, "new", &mut failed);
        let cached = &pipeline.layouts[id];
        assert_eq!(cached.catalog_id, "new");
        assert!(cached.result.frame_id.is_empty());
        assert!(cached.result.points.is_empty());
        assert_eq!(cached.result.stats[0].value, "Inference failed");
        assert_eq!(cached.result.sections, [json!({"id": "new-controls"})]);
    }

    #[test]
    fn dimensions_timestamp_attachments_preserve_fractional_epoch_values() {
        let mut catalog = Catalog::default();
        let origin = Origin {
            order: 0,
            plugin_id: "test".into(),
            alias: "test".into(),
        };
        let key = "std.created_at";
        let times = [1_735_707_599.875_f64, 1_735_707_600.125];
        for (index, time) in times.into_iter().enumerate() {
            catalog.upsert(
                &origin,
                SourceItem {
                    item_key: ItemKey::parse(format!("url:{index}")).unwrap(),
                    primary_kind: "image".into(),
                    status: Default::default(),
                    local_file: None,
                    face_label: None,
                    representations: Vec::new(),
                    facets: BTreeMap::from([(key.into(), FacetValue::Float(time))]),
                    caps: Vec::new(),
                },
            );
        }
        let schemas = BTreeMap::from([(
            key.into(),
            FacetSchema {
                key: key.into(),
                display_name: "Created at".into(),
                kind: spatial_plugin_protocol::FacetValueKind::Numeric,
            },
        )]);
        let keys = [key.into()];
        let (columns, attachments) =
            layout_columns(&catalog.ordered_items(), &schemas, Some(&keys), true);
        let [FacetColumn::NumericF64 {
            key: actual,
            attachment_id,
            len,
            ..
        }] = columns.as_slice()
        else {
            panic!("expected one numeric_f64 timestamp column");
        };
        assert_eq!(actual, key);
        assert_eq!(*len, times.len());
        assert_eq!(
            attachments,
            vec![(
                *attachment_id,
                times.into_iter().flat_map(f64::to_le_bytes).collect()
            )]
        );
    }

    #[test]
    fn queued_layout_submit_is_rejected_when_its_layout_is_replaced() {
        let scratch = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::start(scratch.path(), None, &[]).unwrap();
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().into(),
            ProjectionRequest::new(10),
            Identities::default(),
        );
        pipeline.submits.push_back(Submit {
            seq: 3,
            section: "demo::controls".into(),
            alias: "demo".into(),
            layout: Some("demo::rows".into()),
            activated: "demo::apply".into(),
            changes: ControlValues::new(),
        });
        pipeline.applied_submit = 4;
        assert_eq!(pipeline.published_submit(), 2);
        pipeline.poll_layout();
        assert_eq!(pipeline.published_submit(), 4);
        assert_eq!(pipeline.deferred_rejections.front().unwrap().submit_seq, 3);
    }

    #[test]
    fn source_edits_keep_the_other_entry_on_the_same_worker() {
        let scratch = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::start(scratch.path(), None, &[]).unwrap();
        let entry = |id: &str, url: &str| SourceEntry {
            entry_id: id.into(),
            ..UrlCatalog::new(url).to_source_entry()
        };
        let a = entry("a", "https://example.test/a");
        let b = entry("b", "https://example.test/b");
        let c = entry("b", "https://example.test/changed");
        let request = ProjectionRequest::new(8).with_sources(vec![a.clone(), b]);
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().into(),
            request,
            Identities::default(),
        );
        let mut ids = BTreeMap::new();
        for (key, (origin, entry)) in &pipeline.source_specs {
            let id = pipeline.catalog.upsert(
                origin,
                SourceItem {
                    item_key: ItemKey::parse(format!("url:{}", entry.entry_id)).unwrap(),
                    primary_kind: "video".into(),
                    status: Default::default(),
                    local_file: None,
                    face_label: None,
                    representations: vec![],
                    facets: BTreeMap::new(),
                    caps: Vec::new(),
                },
            );
            let ingest = 100 + id;
            ids.insert(entry.entry_id.clone(), (id, ingest));
            pipeline.sources.insert(
                key.clone(),
                SourceWork {
                    origin: origin.clone(),
                    generation: 1,
                    config_rev: 1,
                    ingest,
                    seen: BTreeSet::new(),
                    warnings: BTreeSet::new(),
                    complete: false,
                    failed: false,
                    replied: None,
                    call: None,
                },
            );
        }
        let (a_id, a_ingest) = ids["a"];
        let media_rev = pipeline.catalog.item(a_id).unwrap().media_rev;
        pipeline
            .update_request(ProjectionRequest::new(8).with_sources(vec![c, a]))
            .unwrap();
        assert_eq!(pipeline.sources.len(), 1);
        assert_eq!(pipeline.sources.values().next().unwrap().ingest, a_ingest);
        assert_eq!(pipeline.catalog.item(a_id).unwrap().media_rev, media_rev);
        assert!(pipeline.catalog.item(ids["b"].0).is_none());
    }

    #[test]
    fn adding_an_approved_root_reprobes_a_plugin_file() {
        let scratch = tempfile::tempdir().unwrap();
        let external = scratch.path().join("external");
        std::fs::create_dir(&external).unwrap();
        let image = external.join("picture.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x03\x08\x02\x00\x00\x00\x00\x00\x00\x00").unwrap();
        let supervisor = Supervisor::start(&scratch.path().join("state"), None, &[]).unwrap();
        let request = ProjectionRequest::new(8)
            .with_url_catalogs(vec![UrlCatalog::new("https://example.test")]);
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().join("cache"),
            request,
            Identities::default(),
        );
        let (origin, entry) = pipeline.source_specs.values().next().unwrap();
        assert_eq!(entry.plugin_id, UrlCatalog::SOURCE_PLUGIN_ID);
        assert_eq!(imagesize::size(&image).unwrap().width, 2);
        let source = core_builtin::source_item(&image, &BTreeSet::new()).unwrap();
        let id = pipeline.catalog.upsert(origin, source);
        pipeline.poll_probe();
        assert_eq!(
            pipeline.catalog.item(id).unwrap().facets().get("std.width"),
            None
        );
        pipeline
            .update_request(
                pipeline
                    .request
                    .clone()
                    .with_roots(vec![external.to_string_lossy().into_owned()]),
            )
            .unwrap();
        pipeline.poll_probe();
        assert_eq!(
            pipeline.catalog.item(id).unwrap().facets().get("std.width"),
            Some(&FacetValue::Int(2))
        );
    }

    #[test]
    fn removing_a_validated_source_revokes_already_shared_read_roots() {
        let scratch = tempfile::tempdir().unwrap();
        let media = scratch.path().join("separate");
        std::fs::create_dir(&media).unwrap();
        let manifest = media.join("manifest.json");
        std::fs::write(&manifest, b"{}").unwrap();
        let sibling = media.join("cell.png");
        std::fs::write(&sibling, b"cell").unwrap();
        let entry = SourceEntry {
            plugin_id: "builtin:plot".into(),
            entry_id: "plot".into(),
            config: [(
                "path".into(),
                ControlValue::Text(manifest.to_string_lossy().into_owned()),
            )]
            .into(),
        };
        let supervisor = Supervisor::start(&scratch.path().join("state"), None, &[]).unwrap();
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().join("cache"),
            ProjectionRequest::new(8).with_sources(vec![entry.clone()]),
            Identities::default(),
        );
        let (key, (origin, _)) = pipeline.source_specs.first_key_value().unwrap();
        let (key, origin) = (key.clone(), origin.clone());
        pipeline.source_validation.insert(
            key,
            SourceValidation::Settled(validated_source_roots(&entry.config, &entry.config)),
        );
        pipeline.refresh_source_read_roots();
        let shared = pipeline.source_read_roots.clone();
        assert!(approved_path(&sibling, &shared.read().unwrap()[&origin.plugin_id]).is_some());
        assert!(pipeline.approved_representation(&sibling, Some(&origin)));
        pipeline.update_request(ProjectionRequest::new(8)).unwrap();
        assert!(shared.read().unwrap().is_empty());
        assert!(!pipeline.approved_representation(&sibling, Some(&origin)));
    }

    #[test]
    fn removed_items_do_not_keep_unapproved_probe_entries() {
        let scratch = tempfile::tempdir().unwrap();
        let external = scratch.path().join("external");
        std::fs::create_dir(&external).unwrap();
        let image = external.join("picture.png");
        std::fs::write(&image, b"image").unwrap();
        let supervisor = Supervisor::start(&scratch.path().join("state"), None, &[]).unwrap();
        let request = ProjectionRequest::new(8)
            .with_url_catalogs(vec![UrlCatalog::new("https://example.test")]);
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().join("cache"),
            request,
            Identities::default(),
        );
        let origin = pipeline.source_specs.values().next().unwrap().0.clone();
        let source = core_builtin::source_item(&image, &BTreeSet::new()).unwrap();
        let key = source.item_key.clone();
        let id = pipeline.catalog.upsert(&origin, source);
        pipeline.poll_probe();
        assert!(pipeline.unapproved_probes.contains(&id));
        pipeline.catalog.remove(&origin, &key);
        pipeline.poll_probe();
        assert!(!pipeline.unapproved_probes.contains(&id));
    }

    #[test]
    fn a_source_facet_change_keeps_an_in_flight_primary_probe() {
        let scratch = tempfile::tempdir().unwrap();
        let media = scratch.path().join("media");
        std::fs::create_dir(&media).unwrap();
        let video = media.join("clip.mp4");
        std::fs::write(&video, b"fixture").unwrap();
        let supervisor = Supervisor::start(&scratch.path().join("state"), None, &[]).unwrap();
        let mut pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().join("cache"),
            ProjectionRequest::new(100).with_roots(vec![media.to_string_lossy().into_owned()]),
            Identities::default(),
        );
        let origin = Origin {
            order: 0,
            plugin_id: LOCAL_FS.into(),
            alias: LOCAL_FS.into(),
        };
        let mut source = core_builtin::source_item(&video, &BTreeSet::new()).unwrap();
        let id = pipeline.catalog.upsert(&origin, source.clone());
        let primary_rev = pipeline.catalog.item(id).unwrap().primary_rev;
        let (tx, rx) = mpsc::channel();
        pipeline.probe = Some(Probe {
            id,
            primary_rev,
            rx,
        });
        pipeline.probed.insert(id, primary_rev);

        source
            .facets
            .insert("std.year".into(), FacetValue::Int(2026));
        pipeline.catalog.upsert(&origin, source);
        tx.send((
            BTreeMap::from([("std.duration_s".into(), FacetValue::Float(1.0))]),
            Vec::new(),
        ))
        .unwrap();
        pipeline.poll_probe();

        assert!(pipeline.probe.is_none());
        assert_eq!(
            pipeline
                .catalog
                .item(id)
                .unwrap()
                .facets()
                .get("std.duration_s"),
            Some(&FacetValue::Float(1.0))
        );
    }

    #[test]
    fn axis_layouts_ignore_unused_probe_values_and_track_selected_facets() {
        let inputs = LayoutFacetInputs::Axes {
            controls: vec!["x_axis".into()],
            dependencies: BTreeMap::from([(
                "std.media_length_bucket".into(),
                vec!["std.duration_s".into()],
            )]),
        };
        let columns = [FacetColumn::NumericF32 {
            key: "std.duration_s".into(),
            display_name: "Duration".into(),
            attachment_id: 0,
            len: 1,
        }];
        let revision = |seconds: f32, controls: &ControlValues| {
            layout_facets_revision(
                &columns,
                &vec![(0, seconds.to_le_bytes().to_vec())],
                Some(&inputs),
                controls,
                None,
            )
        };
        let unused = ControlValues::new();
        assert_eq!(revision(2.0, &unused), revision(5.0, &unused));
        let selected = ControlValues::from([(
            "x_axis".into(),
            ControlValue::Text("std.media_length_bucket".into()),
        )]);
        assert_ne!(revision(2.0, &selected), revision(5.0, &selected));
    }
}
