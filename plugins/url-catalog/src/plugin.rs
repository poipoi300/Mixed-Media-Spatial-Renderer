use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Url;
use sha2::{Digest, Sha256};
use spatial_api::{
    ActionJobState, MediaDownload, MediaStream, OpenSourcesMode, PointStatus, SourceSchema,
    TypedEffect,
};
use spatial_plugin_protocol::{
    ActionCancelParams, ActionExecuteParams, ActionExecuteResult, ActionListResult,
    ActionStateParams, ContentStamp, FacetValue, ItemKey, MediaDownloadParams, MediaFetchParams,
    MediaFetchResult, MediaResolveStreamParams, PluginConfigureParams, PluginHealthResult,
    Representation, RepresentationAccess, RepresentationRole, RpcError, SourceIngestParams,
    SourceItem, SourceItemsBatchParams, SourceValidateParams, SourceValidateResult,
};
use spatial_sdk::{
    ActionHandler, CancelToken, PluginContext, PluginLifecycle, RpcFailure, SourceHandler,
};
use url_catalog::{FetchError, FetchEvent, FetchOptions, FetchedItem, MediaKind};

use crate::actions::{
    action_descriptors, compute_linked_page_entries, BeginDownload, DownloadTracker,
    ACTION_COPY_SOURCE_URL, ACTION_DOWNLOAD, ACTION_OPEN_LINKED_PAGE, ACTION_OPEN_SOURCE_URL,
    CAP_DOWNLOADED, CAP_HAS_LINKED_PAGE, CAP_HAS_SOURCE_URL, CAP_ORIGIN, CAP_STREAMABLE,
};
use crate::media::{
    default_mime_for_kind, fetch_bounded_copy, file_stamp, init_cache_for_worker, mime_for_path,
    refresh_versioned_cache, CachePaths, MediaBackend, UrlCatalogBackend, CACHE_VERSION,
};
use crate::schema::{
    parse_catalog_entry, require_http_url, source_schema, validate_source_config, PluginSettings,
    PLUGIN_ID,
};

pub const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const INGEST_BATCH_SIZE: usize = 16;
const CANCEL_BRIDGE_POLL: Duration = Duration::from_millis(20);

#[derive(Clone)]
struct HandleRecord {
    ingest_id: u64,
    item_key: ItemKey,
    item: FetchedItem,
    catalog_dir: PathBuf,
    fetch_options: FetchOptions,
}

#[derive(Clone)]
struct ItemRecord {
    ingest_id: u64,
    item_key: ItemKey,
    source_url: String,
    links_to: Option<String>,
    item: FetchedItem,
    catalog_dir: PathBuf,
    fetch_options: FetchOptions,
}

#[derive(Default)]
struct IngestRegistry {
    scopes: BTreeMap<u64, IngestScope>,
}

#[derive(Default)]
struct IngestScope {
    handles: HashMap<String, HandleRecord>,
    items: HashMap<ItemKey, ItemRecord>,
}

impl IngestRegistry {
    fn lookup_handle(&self, handle: &str) -> Option<&HandleRecord> {
        let (ingest, _) = handle.strip_prefix('i')?.split_once("-h")?;
        self.scopes.get(&ingest.parse().ok()?)?.handles.get(handle)
    }

    fn lookup_item(&self, item_key: &ItemKey, ingest_id: Option<u64>) -> Option<&ItemRecord> {
        if let Some(ingest_id) = ingest_id {
            self.scopes.get(&ingest_id)?.items.get(item_key)
        } else {
            self.scopes
                .values()
                .rev()
                .find_map(|scope| scope.items.get(item_key))
        }
    }

    fn record(&mut self, ingest_id: u64, handle: Option<(String, HandleRecord)>, item: ItemRecord) {
        if let Some(scope) = self.scopes.get_mut(&ingest_id) {
            if let Some((handle, record)) = handle {
                scope.handles.insert(handle, record);
            }
            scope.items.insert(item.item_key.clone(), item);
        }
    }
}

fn download_scope(ingest_id: u64) -> String {
    format!("ingest-{ingest_id}:")
}

fn download_key(ingest_id: u64, key: &ItemKey) -> ItemKey {
    ItemKey::parse(format!("{}{key}", download_scope(ingest_id))).expect("scoped download key")
}

struct CachedInit {
    data_dir: PathBuf,
    fingerprint: String,
    paths: CachePaths,
    _shared_lock: File,
}

struct Inner {
    backend: Arc<dyn MediaBackend>,
    settings: RwLock<PluginSettings>,
    registry: RwLock<IngestRegistry>,
    downloads: Arc<DownloadTracker>,
    handle_seq: AtomicU64,
    cache_initialized: Mutex<Option<CachedInit>>,
}

/// Bundled `builtin:url-catalog` source and action plugin.
#[derive(Clone)]
pub struct UrlCatalogPlugin {
    inner: Arc<Inner>,
}

impl Default for UrlCatalogPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl UrlCatalogPlugin {
    pub fn new() -> Self {
        Self::with_backend(Arc::new(UrlCatalogBackend))
    }

    pub fn with_backend(backend: Arc<dyn MediaBackend>) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                settings: RwLock::new(PluginSettings::default()),
                registry: RwLock::new(IngestRegistry::default()),
                downloads: Arc::new(DownloadTracker::default()),
                handle_seq: AtomicU64::new(1),
                cache_initialized: Mutex::new(None),
            }),
        }
    }

    /// Returns a snapshot of the current plugin settings.
    pub fn settings(&self) -> PluginSettings {
        self.inner
            .settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns the tracked download state for an item, verifying on-disk presence.
    pub fn download_state(&self, item_key: &ItemKey) -> Option<ActionJobState> {
        let record = self.lookup_item(item_key, None).ok()?;
        let existing_saved = self.saved_copy(&record);
        self.with_download_scope(record.ingest_id, |tracker| {
            tracker.state_for(&download_key(record.ingest_id, item_key), existing_saved)
        })
        .flatten()
    }

    /// Runs one-time startup cache initialization (and orphan cleanup when no
    /// other worker holds the shared cache lock) before serving RPC requests.
    pub fn prepare_cache_dir(&self, data_dir: &Path) -> Result<CachePaths> {
        self.ensure_cache_for_dir(data_dir, true)
    }

    fn ensure_cache_for_dir(
        &self,
        data_dir: &Path,
        prune_if_exclusive: bool,
    ) -> Result<CachePaths> {
        let settings = self.settings();
        let fingerprint = settings.fingerprint();
        let mut init = self
            .inner
            .cache_initialized
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = init.as_mut() {
            if cached.data_dir == data_dir {
                if cached.fingerprint != fingerprint {
                    cached.paths = refresh_versioned_cache(data_dir, &settings)?;
                    cached.fingerprint = fingerprint;
                }
                return Ok(cached.paths.clone());
            }
        }
        let (paths, shared_lock) = init_cache_for_worker(data_dir, &settings, prune_if_exclusive)?;
        *init = Some(CachedInit {
            data_dir: data_dir.to_path_buf(),
            fingerprint,
            paths: paths.clone(),
            _shared_lock: shared_lock,
        });
        Ok(paths)
    }

    fn ensure_cache(&self, ctx: &PluginContext) -> Result<CachePaths> {
        let data_dir = ctx.data_dir();
        if data_dir.as_os_str().is_empty() {
            return Err(invalid_params("plugin data_dir is not configured"));
        }
        self.ensure_cache_for_dir(data_dir, false)
    }

    fn lookup_handle(&self, item_key: &ItemKey, handle: &str) -> Result<HandleRecord> {
        let registry = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = registry.lookup_handle(handle) else {
            return Err(invalid_params(format!(
                "unknown or stale stream handle `{handle}`"
            )));
        };
        if &record.item_key != item_key {
            return Err(invalid_params(format!(
                "stream handle `{handle}` does not match item `{item_key}`"
            )));
        }
        Ok(record.clone())
    }

    fn lookup_item(&self, item_key: &ItemKey, ingest_id: Option<u64>) -> Result<ItemRecord> {
        let registry = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .lookup_item(item_key, ingest_id)
            .cloned()
            .ok_or_else(|| invalid_params(format!("unknown item `{item_key}`")))
    }

    fn with_download_scope<T>(
        &self,
        ingest_id: u64,
        use_tracker: impl FnOnce(&DownloadTracker) -> T,
    ) -> Option<T> {
        let registry = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .scopes
            .contains_key(&ingest_id)
            .then(|| use_tracker(&self.inner.downloads))
    }

    fn saved_copy(&self, record: &ItemRecord) -> Option<PathBuf> {
        let stream = record.item.stream.as_ref()?;
        self.inner
            .backend
            .saved_copy(&record.catalog_dir, &stream.url)
    }

    fn next_handle(&self, ingest_id: u64) -> String {
        let seq = self.inner.handle_seq.fetch_add(1, Ordering::Relaxed);
        format!("i{ingest_id}-h{seq}")
    }

    fn build_source_item(
        &self,
        ingest_id: u64,
        alias: &str,
        catalog_hash: &str,
        catalog_dir: &Path,
        fetch_options: &FetchOptions,
        item: &FetchedItem,
    ) -> (SourceItem, Option<(String, HandleRecord)>, ItemRecord) {
        let item_key = stable_item_key(catalog_hash, item);
        let source_url = item
            .stream
            .as_ref()
            .map_or_else(|| item.media_url.clone(), |stream| stream.url.clone());

        let has_saved_copy = item
            .stream
            .as_ref()
            .and_then(|stream| self.inner.backend.saved_copy(catalog_dir, &stream.url))
            .is_some_and(|path| path.is_file());
        let is_downloaded = has_saved_copy || (item.stream.is_none() && item.path.is_file()) || {
            self.inner
                .downloads
                .state_for(&download_key(ingest_id, &item_key), None)
                .is_some_and(|state| state.status == spatial_api::ActionJobStatus::Completed)
        };

        let mut representations = Vec::new();
        let mut handle_entry = None;
        let mut known_width = item.stream.as_ref().and_then(|s| s.width);
        let mut known_height = item.stream.as_ref().and_then(|s| s.height);
        let known_duration = item.stream.as_ref().and_then(|s| s.duration_seconds);

        if let Some(stream) = &item.stream {
            let handle = self.next_handle(ingest_id);
            let stream_mime = stream_mime_for_url(&stream.url);
            let stream_version = hex::encode(&Sha256::digest(stream.url.as_bytes())[..8]);
            representations.push(Representation {
                role: RepresentationRole::Primary,
                mime: stream_mime,
                access: RepresentationAccess::PluginStream {
                    handle: handle.clone(),
                },
                stamp: Some(ContentStamp::Stream {
                    version: stream_version,
                }),
                width: stream.width,
                height: stream.height,
                duration_seconds: stream.duration_seconds,
            });
            handle_entry = Some((
                handle,
                HandleRecord {
                    ingest_id,
                    item_key: item_key.clone(),
                    item: item.clone(),
                    catalog_dir: catalog_dir.to_path_buf(),
                    fetch_options: fetch_options.clone(),
                },
            ));

            // Emit thumbnail only when it actually exists on disk; when thumbnail
            // download fails, omit it and rely on `face_label` + `PluginStream`.
            if !item.path.as_os_str().is_empty() && item.path.is_file() {
                let thumb_path = item
                    .path
                    .canonicalize()
                    .unwrap_or_else(|_| item.path.clone());
                let (tw, th) = probe_image_dimensions(&thumb_path);
                if known_width.is_none() {
                    known_width = tw;
                }
                if known_height.is_none() {
                    known_height = th;
                }
                representations.push(Representation {
                    role: RepresentationRole::Thumbnail,
                    mime: mime_for_path(&thumb_path, MediaKind::Image),
                    access: RepresentationAccess::FilePath {
                        path: thumb_path.to_string_lossy().into_owned(),
                    },
                    stamp: file_stamp(&thumb_path).ok(),
                    width: tw,
                    height: th,
                    duration_seconds: None,
                });
            }
        } else if !item.path.as_os_str().is_empty() && item.path.is_file() {
            let local_path = item
                .path
                .canonicalize()
                .unwrap_or_else(|_| item.path.clone());
            let (w, h) = if item.media_kind == MediaKind::Image {
                probe_image_dimensions(&local_path)
            } else {
                (None, None)
            };
            known_width = w;
            known_height = h;
            let handle = self.next_handle(ingest_id);
            representations.push(Representation {
                role: RepresentationRole::Primary,
                mime: mime_for_path(&local_path, item.media_kind),
                access: RepresentationAccess::FilePath {
                    path: local_path.to_string_lossy().into_owned(),
                },
                stamp: file_stamp(&local_path).ok(),
                width: w,
                height: h,
                duration_seconds: None,
            });
            handle_entry = Some((
                handle,
                HandleRecord {
                    ingest_id,
                    item_key: item_key.clone(),
                    item: item.clone(),
                    catalog_dir: catalog_dir.to_path_buf(),
                    fetch_options: fetch_options.clone(),
                },
            ));
        }

        let mut facets = BTreeMap::new();
        facets.insert(
            "std.hierarchy".to_owned(),
            FacetValue::List(vec![
                item.hierarchy.catalog.clone(),
                item.hierarchy.page.clone(),
                item.hierarchy.linked_page.clone(),
            ]),
        );
        if !source_url.is_empty() {
            facets.insert(
                "std.source_url".to_owned(),
                FacetValue::Text(source_url.clone()),
            );
        }
        if let Some(links_to) = &item.links_to {
            facets.insert(
                "std.links_to".to_owned(),
                FacetValue::Text(links_to.clone()),
            );
        }
        if let Some(width) = known_width {
            facets.insert("std.width".to_owned(), FacetValue::Int(i64::from(width)));
        }
        if let Some(height) = known_height {
            facets.insert("std.height".to_owned(), FacetValue::Int(i64::from(height)));
        }
        if let Some(duration) = known_duration {
            facets.insert(
                "std.duration_seconds".to_owned(),
                FacetValue::Float(f64::from(duration)),
            );
        }

        let facet_prefix = if alias.is_empty() {
            "url-catalog"
        } else {
            alias
        };
        facets.insert(
            format!("{facet_prefix}.catalog"),
            FacetValue::Text(item.hierarchy.catalog.clone()),
        );
        facets.insert(
            format!("{facet_prefix}.page"),
            FacetValue::Text(item.hierarchy.page.clone()),
        );
        facets.insert(
            format!("{facet_prefix}.linked_page"),
            FacetValue::Text(item.hierarchy.linked_page.clone()),
        );
        facets.insert(
            format!("{facet_prefix}.page_url"),
            FacetValue::Text(item.page_url.clone()),
        );
        if let Some(host) = Url::parse(&item.page_url)
            .ok()
            .or_else(|| Url::parse(&source_url).ok())
            .and_then(|url| url.host_str().map(str::to_owned))
        {
            facets.insert(format!("{facet_prefix}.host"), FacetValue::Text(host));
        }
        if let Some(page_number) = item.page_number {
            facets.insert(
                format!("{facet_prefix}.page_number"),
                FacetValue::Int(i64::from(page_number)),
            );
        }
        facets.insert(
            format!("{facet_prefix}.streamed"),
            FacetValue::Bool(item.stream.is_some()),
        );
        if let Some(title) = item
            .stream
            .as_ref()
            .and_then(|stream| stream.title.as_ref())
        {
            facets.insert(
                format!("{facet_prefix}.title"),
                FacetValue::Text(title.clone()),
            );
        }

        let mut caps = vec![CAP_ORIGIN.to_owned()];
        if !source_url.is_empty() {
            caps.push(CAP_HAS_SOURCE_URL.to_owned());
        }
        if item.links_to.is_some() {
            caps.push(CAP_HAS_LINKED_PAGE.to_owned());
        }
        if item.stream.is_some() {
            caps.push(CAP_STREAMABLE.to_owned());
        }
        if is_downloaded {
            caps.push(CAP_DOWNLOADED.to_owned());
        }

        let face_label = Some(human_readable_label(item, &source_url));

        let source_item = SourceItem {
            item_key: item_key.clone(),
            primary_kind: item.media_kind.media_type().to_owned(),
            status: PointStatus::Ready,
            local_file: None,
            face_label,
            representations,
            facets,
            caps,
        };
        let item_record = ItemRecord {
            ingest_id,
            item_key,
            source_url,
            links_to: item.links_to.clone(),
            item: item.clone(),
            catalog_dir: catalog_dir.to_path_buf(),
            fetch_options: fetch_options.clone(),
        };
        (source_item, handle_entry, item_record)
    }
}

impl PluginLifecycle for UrlCatalogPlugin {
    fn plugin_version(&self) -> &str {
        PLUGIN_VERSION
    }

    fn capabilities(&self) -> Vec<String> {
        vec!["source".to_owned(), "action".to_owned()]
    }

    fn cache_version(&self) -> Option<&str> {
        Some(CACHE_VERSION)
    }

    fn configure(&self, ctx: &PluginContext, params: PluginConfigureParams) -> Result<()> {
        let parsed = PluginSettings::from_control_values(&params.settings);
        {
            let mut settings = self
                .inner
                .settings
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *settings = parsed;
        }
        if !ctx.data_dir().as_os_str().is_empty() {
            self.ensure_cache_for_dir(ctx.data_dir(), false)?;
        }
        Ok(())
    }

    fn health(&self, _ctx: &PluginContext) -> Result<PluginHealthResult> {
        Ok(PluginHealthResult {
            ok: true,
            message: None,
        })
    }

    fn shutdown(&self, _ctx: &PluginContext) -> Result<()> {
        self.inner.downloads.cancel_all();
        Ok(())
    }
}

impl SourceHandler for UrlCatalogPlugin {
    fn schema(&self, ctx: &PluginContext) -> Result<SourceSchema> {
        Ok(source_schema(ctx.plugin_id(), ctx.alias()))
    }

    fn validate(
        &self,
        _ctx: &PluginContext,
        params: SourceValidateParams,
    ) -> Result<SourceValidateResult> {
        Ok(validate_source_config(&params.config))
    }

    fn ingest(
        &self,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: SourceIngestParams,
    ) -> Result<()> {
        let ingest_id = params.ingest_id;
        {
            let mut registry = self
                .inner
                .registry
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cancel.check()?;
            registry.scopes.entry(ingest_id).or_default();
        }
        let cache = self.ensure_cache(ctx)?;
        let settings = self.settings();
        let alias = ctx.alias().to_owned();

        let mut seq = 0u64;
        let mut pending_batch: Vec<SourceItem> = Vec::with_capacity(INGEST_BATCH_SIZE);

        for entry in &params.entries {
            cancel.check()?;
            let parsed =
                parse_catalog_entry(&entry.config, settings.default_cookie_browser.as_deref())
                    .map_err(|error| invalid_params(error.to_string()))?;

            let fetch_options = FetchOptions {
                cache_dir: cache.catalogs_dir.clone(),
                yt_dlp: settings.yt_dlp_path.clone(),
                cookies_from_browser: parsed.cookies_from_browser.clone(),
            };
            let catalog_dir =
                url_catalog::catalog_directory(&fetch_options.cache_dir, &parsed.catalog);
            let cat_hash = catalog_hash(&parsed.catalog.url);

            let entry_cancel = Arc::new(AtomicBool::new(false));
            let reached_item_limit = Arc::new(AtomicBool::new(false));
            let _bridge = CancelBridge::spawn(cancel.clone(), Arc::clone(&entry_cancel));

            let mut entry_emitted = 0usize;
            let mut entry_seen_keys: HashSet<ItemKey> = HashSet::new();
            let mut send_error: Option<anyhow::Error> = None;

            let fetch_result = self.inner.backend.fetch_catalog(
                &parsed.catalog,
                parsed.page_step,
                &fetch_options,
                &entry_cancel,
                &mut |event| {
                    if send_error.is_some() || cancel.is_cancelled() {
                        entry_cancel.store(true, Ordering::Release);
                        return;
                    }
                    match event {
                        FetchEvent::Item(item) => {
                            if parsed.max_items.is_some_and(|limit| entry_emitted >= limit) {
                                reached_item_limit.store(true, Ordering::Release);
                                entry_cancel.store(true, Ordering::Release);
                                return;
                            }
                            let (source_item, handle_entry, item_record) = self.build_source_item(
                                ingest_id,
                                &alias,
                                &cat_hash,
                                &catalog_dir,
                                &fetch_options,
                                &item,
                            );
                            if !entry_seen_keys.insert(source_item.item_key.clone()) {
                                return;
                            }
                            {
                                let mut registry = self
                                    .inner
                                    .registry
                                    .write()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                registry.record(ingest_id, handle_entry, item_record);
                            }
                            pending_batch.push(source_item);
                            entry_emitted += 1;

                            if parsed.max_items.is_some_and(|limit| entry_emitted >= limit) {
                                reached_item_limit.store(true, Ordering::Release);
                                entry_cancel.store(true, Ordering::Release);
                            }

                            if pending_batch.len() >= INGEST_BATCH_SIZE {
                                let items = std::mem::take(&mut pending_batch);
                                if let Err(error) = ctx.send_source_items(SourceItemsBatchParams {
                                    ingest_id,
                                    seq,
                                    items,
                                    removals: Vec::new(),
                                    progress_message: None,
                                    warnings: Vec::new(),
                                    complete: false,
                                }) {
                                    send_error = Some(error);
                                    entry_cancel.store(true, Ordering::Release);
                                } else {
                                    seq += 1;
                                }
                            }
                        }
                        notice => {
                            let (progress_message, warnings) = match notice {
                                FetchEvent::Progress(message) => (Some(message), Vec::new()),
                                FetchEvent::Warning(message) => (None, vec![message]),
                                FetchEvent::Item(_) => unreachable!(),
                            };
                            let batch = SourceItemsBatchParams {
                                ingest_id,
                                seq,
                                items: Vec::new(),
                                removals: Vec::new(),
                                progress_message,
                                warnings,
                                complete: false,
                            };
                            if let Err(error) = ctx.send_source_items(batch) {
                                send_error = Some(error);
                                entry_cancel.store(true, Ordering::Release);
                            } else {
                                seq += 1;
                            }
                        }
                    }
                },
            );

            drop(_bridge);
            if let Some(error) = send_error {
                return Err(error);
            }
            cancel.check()?;

            match fetch_result {
                Ok(fetched) => {
                    // Emit any manifest-backed items (e.g. `as_folder` cached catalogs or
                    // offline fallback) that were not streamed via `FetchEvent::Item`.
                    for item in &fetched.items {
                        cancel.check()?;
                        if parsed.max_items.is_some_and(|limit| entry_emitted >= limit) {
                            break;
                        }
                        let (source_item, handle_entry, item_record) = self.build_source_item(
                            ingest_id,
                            &alias,
                            &cat_hash,
                            &fetched.directory,
                            &fetch_options,
                            item,
                        );
                        if !entry_seen_keys.insert(source_item.item_key.clone()) {
                            continue;
                        }
                        {
                            let mut registry = self
                                .inner
                                .registry
                                .write()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            registry.record(ingest_id, handle_entry, item_record);
                        }
                        pending_batch.push(source_item);
                        entry_emitted += 1;

                        if pending_batch.len() >= INGEST_BATCH_SIZE {
                            let items = std::mem::take(&mut pending_batch);
                            ctx.send_source_items(SourceItemsBatchParams {
                                ingest_id,
                                seq,
                                items,
                                removals: Vec::new(),
                                progress_message: None,
                                warnings: Vec::new(),
                                complete: false,
                            })?;
                            seq += 1;
                        }
                    }
                }
                Err(FetchError::Cancelled) if reached_item_limit.load(Ordering::Acquire) => {
                    // Stopped cleanly at the configured `max_items` cap.
                }
                Err(FetchError::Cancelled) => {
                    return Err(RpcFailure {
                        code: RpcError::CANCELLED,
                        message: "source ingest cancelled".to_owned(),
                    }
                    .into());
                }
                Err(FetchError::InvalidUrl(message)) => {
                    return Err(invalid_params(message));
                }
                Err(FetchError::Io(error)) => {
                    return Err(error).context("failed to read or write URL catalog cache");
                }
            }
        }

        cancel.check()?;

        ctx.send_source_items(SourceItemsBatchParams {
            ingest_id,
            seq,
            items: pending_batch,
            removals: Vec::new(),
            progress_message: None,
            warnings: Vec::new(),
            complete: true,
        })?;
        Ok(())
    }

    fn release_ingest(&self, ingest_id: u64) {
        let mut registry = self
            .inner
            .registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if registry.scopes.remove(&ingest_id).is_some() {
            self.inner
                .downloads
                .forget_scope(&download_scope(ingest_id));
        }
    }

    fn resolve_stream(
        &self,
        _ctx: &PluginContext,
        cancel: &CancelToken,
        params: MediaResolveStreamParams,
    ) -> Result<MediaStream> {
        cancel.check()?;
        let record = self.lookup_handle(&params.item_key, &params.handle)?;
        self.inner
            .backend
            .resolve_stream(&record.item, &record.catalog_dir, &record.fetch_options)
            .map_err(|error| anyhow::anyhow!("resolve stream failed: {error}"))
    }

    fn download(
        &self,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: MediaDownloadParams,
    ) -> Result<MediaDownload> {
        cancel.check()?;
        let cache = self.ensure_cache(ctx)?;
        let record = self.lookup_handle(&params.item_key, &params.handle)?;
        let target_dir = params
            .directory
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or(cache.downloads_dir);

        let atomic_cancel = Arc::new(AtomicBool::new(false));
        let _bridge = CancelBridge::spawn(cancel.clone(), Arc::clone(&atomic_cancel));
        let saved = self
            .inner
            .backend
            .save_media(
                &record.item,
                &record.catalog_dir,
                Some(&target_dir),
                &record.fetch_options,
                &atomic_cancel,
            )
            .map_err(|error| {
                if cancel.is_cancelled() {
                    RpcFailure {
                        code: RpcError::CANCELLED,
                        message: "download cancelled".to_owned(),
                    }
                    .into()
                } else {
                    anyhow::anyhow!("media download failed: {error}")
                }
            })?;
        drop(_bridge);
        cancel.check()?;

        let canonical = saved.canonicalize().unwrap_or(saved);
        self.with_download_scope(record.ingest_id, |tracker| {
            tracker.record_completed(
                download_key(record.ingest_id, &params.item_key),
                canonical.clone(),
            );
        });
        Ok(MediaDownload {
            saved_path: canonical.to_string_lossy().into_owned(),
        })
    }

    fn fetch(
        &self,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: MediaFetchParams,
    ) -> Result<MediaFetchResult> {
        cancel.check()?;
        let cache = self.ensure_cache(ctx)?;
        let settings = self.settings();
        let record = self.lookup_handle(&params.item_key, &params.handle)?;

        fetch_bounded_copy(
            self.inner.backend.as_ref(),
            &record.item,
            &record.catalog_dir,
            &record.fetch_options,
            &cache.fetched_dir,
            params.role,
            &params.mime,
            settings.max_fetch_bytes,
            cancel,
        )
    }
}

impl ActionHandler for UrlCatalogPlugin {
    fn list(&self, ctx: &PluginContext) -> Result<ActionListResult> {
        Ok(ActionListResult {
            actions: action_descriptors(ctx.plugin_id()),
        })
    }

    fn state(&self, ctx: &PluginContext, params: ActionStateParams) -> Result<ActionListResult> {
        let descriptor = self
            .lookup_item(&params.item_key, params.ingest_id)
            .ok()
            .and_then(|record| {
                let existing_saved = self.saved_copy(&record);
                self.with_download_scope(record.ingest_id, |tracker| {
                    tracker.descriptor_for(
                        ctx.plugin_id(),
                        &download_key(record.ingest_id, &params.item_key),
                        existing_saved,
                    )
                })
            })
            .unwrap_or_else(|| {
                self.inner
                    .downloads
                    .descriptor_for(ctx.plugin_id(), &params.item_key, None)
            });
        Ok(ActionListResult {
            actions: vec![descriptor],
        })
    }

    fn execute(
        &self,
        ctx: &PluginContext,
        cancel: &CancelToken,
        params: ActionExecuteParams,
    ) -> Result<ActionExecuteResult> {
        cancel.check()?;
        let item_key = params
            .item_keys
            .first()
            .ok_or_else(|| invalid_params("action requires a target item_key"))?
            .clone();
        let record = self.lookup_item(&item_key, params.ingest_ids.first().copied().flatten())?;

        match params.action_id.as_str() {
            ACTION_COPY_SOURCE_URL => {
                if record.source_url.is_empty() {
                    return Err(invalid_params("item has no source URL"));
                }
                Ok(ActionExecuteResult {
                    effects: vec![
                        TypedEffect::CopyText {
                            text: record.source_url,
                        },
                        TypedEffect::Toast {
                            message: "Copied source address".to_owned(),
                            is_error: false,
                        },
                    ],
                    state: None,
                })
            }
            ACTION_OPEN_SOURCE_URL => {
                let url = require_http_url(&record.source_url)
                    .map_err(|error| invalid_params(error.to_string()))?;
                Ok(ActionExecuteResult {
                    effects: vec![TypedEffect::OpenUrl { url }],
                    state: None,
                })
            }
            ACTION_OPEN_LINKED_PAGE => {
                let target_url = record
                    .links_to
                    .as_deref()
                    .ok_or_else(|| invalid_params("item has no linked page"))?;
                let plugin_id = if ctx.plugin_id().is_empty() {
                    PLUGIN_ID
                } else {
                    ctx.plugin_id()
                };
                let entries =
                    compute_linked_page_entries(&params.current_entries, target_url, plugin_id)
                        .map_err(|error| invalid_params(error.to_string()))?;
                Ok(ActionExecuteResult {
                    effects: vec![
                        TypedEffect::OpenSources {
                            entries,
                            mode: OpenSourcesMode::Replace,
                            push_history: true,
                        },
                        TypedEffect::Toast {
                            message: "Opening the linked page\u{2026}".to_owned(),
                            is_error: false,
                        },
                    ],
                    state: None,
                })
            }
            ACTION_DOWNLOAD => {
                let existing_saved = self.saved_copy(&record);
                let job_key = download_key(record.ingest_id, &item_key);
                let download = self
                    .with_download_scope(record.ingest_id, |tracker| {
                        tracker.begin(job_key.clone(), params.job_id.clone(), existing_saved)
                    })
                    .ok_or_else(|| invalid_params("catalog ingest was released"))?;
                match download {
                    BeginDownload::AlreadyCompleted { path, state } => Ok(ActionExecuteResult {
                        effects: vec![TypedEffect::RevealPath { path }],
                        state: Some(state),
                    }),
                    BeginDownload::AlreadyRunning { job_id, state } => Ok(ActionExecuteResult {
                        effects: vec![TypedEffect::SetActionState {
                            job_id,
                            state: state.clone(),
                        }],
                        state: Some(state),
                    }),
                    BeginDownload::Started {
                        cancel: job_cancel,
                        state,
                    } => {
                        let target_dir = match params
                            .download_directory
                            .as_deref()
                            .map(str::trim)
                            .filter(|dir| !dir.is_empty())
                        {
                            Some(dir) => PathBuf::from(dir),
                            None => self.ensure_cache(ctx)?.downloads_dir,
                        };
                        let backend = Arc::clone(&self.inner.backend);
                        let tracker = Arc::clone(&self.inner.downloads);
                        let job_id = params.job_id.clone();
                        let item = record.item;
                        let catalog_dir = record.catalog_dir;
                        let fetch_options = record.fetch_options;

                        thread::Builder::new()
                            .name("url-catalog-download".into())
                            .spawn(move || {
                                let outcome = backend.save_media(
                                    &item,
                                    &catalog_dir,
                                    Some(&target_dir),
                                    &fetch_options,
                                    &job_cancel,
                                );
                                let cancelled = job_cancel.load(Ordering::Acquire);
                                tracker.finish(&job_key, &job_id, outcome, cancelled);
                            })
                            .context("spawn download worker")?;

                        Ok(ActionExecuteResult {
                            effects: vec![
                                TypedEffect::SetActionState {
                                    job_id: params.job_id,
                                    state: state.clone(),
                                },
                                TypedEffect::Toast {
                                    message: "Saving media\u{2026}".to_owned(),
                                    is_error: false,
                                },
                            ],
                            state: Some(state),
                        })
                    }
                }
            }
            other => Err(invalid_params(format!("unknown action `{other}`"))),
        }
    }

    fn cancel(&self, _ctx: &PluginContext, params: ActionCancelParams) -> Result<()> {
        let _ = self.inner.downloads.cancel(&params.job_id);
        Ok(())
    }
}

/// Computes the deterministic catalog hash from the catalog URL (never cache paths).
pub fn catalog_hash(catalog_url: &str) -> String {
    let digest = Sha256::digest(catalog_url.trim().as_bytes());
    hex::encode(&digest[..8])
}

/// Computes the stable origin-keyed [`ItemKey`] (`url:<catalog-hash>:<item-hash>`)
/// independent of local cache file paths.
pub fn stable_item_key(catalog_hash: &str, item: &FetchedItem) -> ItemKey {
    let origin_id = if let Some(links_to) = &item.links_to {
        format!("link:{}", links_to.trim())
    } else if let Some(stream) = &item.stream {
        format!("stream:{}", stream.url.trim())
    } else {
        format!("media:{}", item.media_url.trim())
    };
    let digest = Sha256::digest(origin_id.as_bytes());
    let item_hash = hex::encode(&digest[..8]);
    ItemKey::url_catalog(catalog_hash, &item_hash)
}

fn human_readable_label(item: &FetchedItem, source_url: &str) -> String {
    if let Some(title) = item
        .stream
        .as_ref()
        .and_then(|stream| stream.title.as_deref())
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return title.to_owned();
    }
    if !item.path.as_os_str().is_empty() {
        if let Some(name) = item
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
        {
            return name.to_owned();
        }
    }
    if let Ok(parsed) = Url::parse(source_url) {
        if let Some(segment) = parsed
            .path_segments()
            .and_then(|segments| segments.rev().find(|segment| !segment.is_empty()))
        {
            return segment.to_owned();
        }
        if let Some(host) = parsed.host_str().filter(|host| !host.is_empty()) {
            return host.to_owned();
        }
    }
    if !source_url.is_empty() {
        source_url.to_owned()
    } else {
        item.media_kind.media_type().to_owned()
    }
}

fn stream_mime_for_url(url: &str) -> String {
    if let Ok(parsed) = Url::parse(url) {
        let path = Path::new(parsed.path());
        if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
            match ext.to_ascii_lowercase().as_str() {
                "webm" => return "video/webm".to_owned(),
                "mkv" => return "video/x-matroska".to_owned(),
                "mov" => return "video/quicktime".to_owned(),
                "mp4" | "m4v" => return "video/mp4".to_owned(),
                _ => {}
            }
        }
    }
    default_mime_for_kind(MediaKind::Video).to_owned()
}

fn probe_image_dimensions(path: &Path) -> (Option<u32>, Option<u32>) {
    imagesize::size(path)
        .ok()
        .and_then(|size| {
            Some((
                u32::try_from(size.width).ok()?,
                u32::try_from(size.height).ok()?,
            ))
        })
        .unzip()
}

fn invalid_params(message: impl Into<String>) -> anyhow::Error {
    RpcFailure {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
    .into()
}

/// Bridges a `spatial_sdk::CancelToken` to an `AtomicBool` for blocking `url_catalog` calls.
struct CancelBridge {
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CancelBridge {
    fn spawn(token: CancelToken, target: Arc<AtomicBool>) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&done);
        let handle = thread::Builder::new()
            .name("url-catalog-cancel-bridge".into())
            .spawn(move || {
                while !done_flag.load(Ordering::Acquire) {
                    if token.is_cancelled() {
                        target.store(true, Ordering::Release);
                        return;
                    }
                    thread::sleep(CANCEL_BRIDGE_POLL);
                }
            })
            .ok();
        Self { done, handle }
    }
}

impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
