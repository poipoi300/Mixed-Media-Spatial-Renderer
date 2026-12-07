//! The install transaction and the uninstall and rollback operations.
//!
//! Every change follows the same shape: stage new directories next to the
//! live ones, start the new version alongside the old, commit the lockfile
//! atomically, and only then swap the supervisor over and stop what was
//! replaced. A failure before the commit deletes what was staged and leaves
//! everything that was running untouched.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use spatial_api::{
    PluginInstallEvent, PluginPreviewOp, PluginPreviewRequest, PluginPreviewResponse,
    PluginSummary, PluginsListResponse,
};
use spatial_plugin_protocol::{
    manifest::LOCKFILE_SCHEMA_VERSION, CanonicalPluginId, LockedPlugin, PluginManifest,
    PluginsLockfile,
};

use super::build::{self, BuildJob, Tick};
use super::lock::InstallLock;
use super::{lockfile, probe, read_config, Inner, PkgError, PlanNode, StoredPlan};
use crate::core_builtin::GRID;
use crate::registry::{Plugin, PluginChange};

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Install cancelled")
    }
}

impl std::error::Error for Cancelled {}

struct Out<'a> {
    sink: &'a mut dyn FnMut(PluginInstallEvent) -> bool,
    /// Set once the receiver asked to stop; every later step then stops too.
    cancelled: bool,
}

impl Out<'_> {
    fn emit(&mut self, event: PluginInstallEvent) -> Result<()> {
        if !self.cancelled && !(self.sink)(event) {
            self.cancelled = true;
        }
        if self.cancelled {
            Err(Cancelled.into())
        } else {
            Ok(())
        }
    }

    fn progress(
        &mut self,
        id: Option<&CanonicalPluginId>,
        message: impl Into<String>,
    ) -> Result<()> {
        self.emit(PluginInstallEvent::Progress {
            plugin_id: id.map(ToString::to_string),
            message: message.into(),
        })
    }

    fn tick(&mut self, id: &CanonicalPluginId, tick: Tick) -> bool {
        self.emit(match tick {
            Tick::Line(line) => PluginInstallEvent::Log {
                plugin_id: id.to_string(),
                line,
            },
            Tick::Idle => PluginInstallEvent::Heartbeat,
        })
        .is_ok()
    }
}

/// An install that has taken the install lock and spent its plan.
pub struct InstallJob {
    inner: Arc<Inner>,
    plan: StoredPlan,
    current: PluginsLockfile,
    _lock: InstallLock,
}

impl InstallJob {
    pub(super) fn new(
        inner: Arc<Inner>,
        plan: StoredPlan,
        current: PluginsLockfile,
        lock: InstallLock,
    ) -> Self {
        Self {
            inner,
            plan,
            current,
            _lock: lock,
        }
    }

    /// Runs the install, reporting through `sink`; `sink` returning `false`
    /// cancels it. Ends with exactly one `Done` or `Error` event unless
    /// cancelled.
    pub fn run(self, mut sink: impl FnMut(PluginInstallEvent) -> bool) {
        let mut out = Out {
            sink: &mut sink,
            cancelled: false,
        };
        match self.execute(&mut out) {
            Ok(plugins) => {
                let _ = out.emit(PluginInstallEvent::Done { plugins });
            }
            Err(error) if error.is::<Cancelled>() => {}
            Err(error) => {
                let _ = out.emit(PluginInstallEvent::Error {
                    message: format!("{error:#}"),
                });
            }
        }
    }

    fn execute(&self, out: &mut Out<'_>) -> Result<Vec<PluginSummary>> {
        let inner = &self.inner;
        let deadline = Instant::now() + inner.timeout;
        let mut created: Vec<PathBuf> = Vec::new();
        let staged = self.stage(out, deadline, &mut created);
        let plugins = match staged {
            Ok(plugins) => plugins,
            Err(error) => {
                discard(&created);
                return Err(error);
            }
        };
        let next = PluginsLockfile {
            schema_version: LOCKFILE_SCHEMA_VERSION,
            generation: self.current.generation + 1,
            plugins: self.plan.lockfile.clone(),
        };
        if let Err(error) = out
            .progress(None, "Committing the new plugin set")
            .and_then(|()| lockfile::commit(&inner.state, &next))
        {
            discard(&created);
            return Err(error);
        }
        let removes = removed_ids(&self.current, &next);
        let (rollback_available, rollback_ids) = super::rollback_state(&inner.state);
        let _ = out.progress(None, "Switching to the new versions");
        let list = inner.supervisor.apply(PluginChange {
            upserts: plugins,
            removes,
            rollback_available,
            rollback_ids,
        })?;
        if let Err(error) = lockfile::collect_garbage(&inner.state) {
            let _ = out.progress(None, format!("Cleanup skipped: {error:#}"));
        }
        Ok(list.plugins)
    }

    /// Fetches, builds and starts every changed node. Directories created
    /// along the way are recorded in `created`.
    fn stage(
        &self,
        out: &mut Out<'_>,
        deadline: Instant,
        created: &mut Vec<PathBuf>,
    ) -> Result<Vec<Plugin>> {
        let config = read_config(&self.inner.state);
        let mut plugins = Vec::new();
        for node in self.plan.nodes.iter().filter(|node| node.fetch) {
            if Instant::now() >= deadline {
                bail!(
                    "The install ran longer than {} seconds and was stopped",
                    self.inner.timeout.as_secs()
                );
            }
            let id = &node.locked.id;
            out.progress(Some(id), format!("Installing {id} {}", node.locked.version))?;
            self.fetch_and_build(node, out, deadline, created)?;
            let plugin = lockfile::plugin_from_lock(
                &self.inner.state,
                &node.locked,
                config.is_enabled(id),
                config.settings_for(id),
            )?;
            out.progress(
                Some(id),
                format!(
                    "Starting {} alongside the running version",
                    node.locked.version
                ),
            )?;
            probe::probe(&plugin)
                .with_context(|| format!("{id} {} did not start", node.locked.version))?;
            plugins.push(plugin);
        }
        Ok(plugins)
    }

    fn fetch_and_build(
        &self,
        node: &PlanNode,
        out: &mut Out<'_>,
        deadline: Instant,
        created: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let inner = &self.inner;
        let state = &inner.state;
        let id = &node.locked.id;
        let root = lockfile::code_root(state, &node.locked)?;
        let data = lockfile::data_path(state, &node.locked)?;
        let reused = root.exists();
        if !reused {
            if let Some(parent) = root.parent() {
                fs::create_dir_all(parent)?;
            }
            created.push(root.clone());
            out.progress(
                Some(id),
                format!("Fetching commit {}", &node.locked.commit_sha[..12]),
            )?;
            inner
                .fetcher
                .checkout(id, &node.locked.commit_sha, &root)
                .with_context(|| format!("Fetch {id}"))?;
        }
        let dir = lockfile::plugin_dir(state, &node.locked)?;
        let raw = fs::read_to_string(dir.join(lockfile::MANIFEST)).with_context(|| {
            format!("{id} has no {} at the approved commit", lockfile::MANIFEST)
        })?;
        if PluginManifest::sha256_of_raw(&raw) != node.locked.manifest_sha256 {
            bail!("The manifest of {id} changed after the plan was approved");
        }
        let manifest = PluginManifest::parse_toml(&raw)?;
        if manifest.version != node.locked.version
            || manifest.permissions.digest() != node.locked.permissions_digest
        {
            bail!("{id} no longer matches the approved plan");
        }
        let plain = Path::new(&manifest.entry)
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        if !plain {
            bail!(
                "The entry `{}` of {id} must be a relative path inside the plugin",
                manifest.entry
            );
        }
        if !reused {
            if let Some(asset) = &node.asset {
                out.progress(Some(id), "Downloading the prebuilt release asset")?;
                let target = dir.join(&manifest.entry);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                inner
                    .fetcher
                    .download_asset(&asset.url, &target, &asset.sha256)
                    .with_context(|| format!("Download the release asset of {id}"))?;
                out.progress(Some(id), "Release asset digest verified")?;
            } else {
                build::validate_packaging(manifest.runtime, &dir)?;
                out.progress(Some(id), format!("Building: {}", node.locked.build_recipe))?;
                let mut tick = |tick: Tick| out.tick(id, tick);
                inner.builder.build(&mut BuildJob {
                    id,
                    manifest: &manifest,
                    dir: &dir,
                    deadline,
                    tick: &mut tick,
                })?;
            }
        }
        let entry = dir.join(&manifest.entry);
        let inside = entry
            .canonicalize()
            .ok()
            .zip(dir.canonicalize().ok())
            .is_some_and(|(entry, dir)| entry.starts_with(dir) && entry.is_file());
        if !inside {
            bail!(
                "{id} has no runnable entry `{}` after {}",
                manifest.entry,
                node.locked.build_recipe
            );
        }
        if !data.exists() {
            created.push(data.clone());
            match &node.previous {
                Some(previous) => {
                    let old = lockfile::data_path(state, previous)?;
                    out.progress(Some(id), "Copying the previous version's data")?;
                    if old.is_dir() {
                        lockfile::copy_tree(&old, &data)?;
                    } else {
                        fs::create_dir_all(&data)?;
                    }
                }
                None => fs::create_dir_all(&data)?,
            }
        }
        Ok(())
    }
}

fn discard(created: &[PathBuf]) {
    for dir in created.iter().rev() {
        let _ = fs::remove_dir_all(dir);
        if let Some(parent) = dir.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

fn removed_ids(before: &PluginsLockfile, after: &PluginsLockfile) -> Vec<String> {
    before
        .plugins
        .iter()
        .filter(|entry| after.find(&entry.id).is_none())
        .map(|entry| entry.id.to_string())
        .collect()
}

/// Drops entries no root reaches.
fn prune_unreachable(plugins: &mut Vec<LockedPlugin>) {
    let mut reachable: BTreeSet<CanonicalPluginId> = plugins
        .iter()
        .filter(|entry| entry.root)
        .map(|entry| entry.id.clone())
        .collect();
    loop {
        let before = reachable.len();
        let next: Vec<_> = plugins
            .iter()
            .filter(|entry| reachable.contains(&entry.id))
            .flat_map(|entry| entry.dependencies.iter().cloned())
            .collect();
        reachable.extend(next);
        if reachable.len() == before {
            break;
        }
    }
    plugins.retain(|entry| reachable.contains(&entry.id));
}

pub(super) fn uninstall(
    inner: &Arc<Inner>,
    _lock: InstallLock,
    raw: &str,
) -> Result<PluginsListResponse, PkgError> {
    let id =
        CanonicalPluginId::parse(raw).map_err(|error| PkgError::BadRequest(error.to_string()))?;
    match &id {
        CanonicalPluginId::Builtin(_) => {
            return Err(PkgError::BadRequest(
                "Built-in plugins ship with the host and cannot be uninstalled.".to_owned(),
            ))
        }
        CanonicalPluginId::LocalPath(_) => return Err(PkgError::BadRequest(
            "Local path plugins are registered with --path-plugin; stop passing it to remove one."
                .to_owned(),
        )),
        CanonicalPluginId::GitHub { .. } => {}
    }
    let current = lockfile::load_current(&inner.state)?;
    let entry = current
        .find(&id)
        .ok_or_else(|| PkgError::NotFound(format!("{id} is not installed.")))?;
    let dependents = match inner.supervisor.preview(PluginPreviewRequest {
        op: PluginPreviewOp::Uninstall,
        plugin_ids: vec![id.to_string()],
        plan_id: None,
    }) {
        Ok(preview) => preview.blocked_by_dependents,
        Err(_) => current
            .plugins
            .iter()
            .filter(|other| other.id != id && other.dependencies.contains(&id))
            .map(|other| other.id.to_string())
            .collect(),
    };
    if !dependents.is_empty() {
        return Err(PkgError::Conflict(format!(
            "Cannot uninstall {} because these installed plugins depend on it: {}.",
            entry.id,
            dependents.join(", ")
        )));
    }
    let mut plugins: Vec<_> = current
        .plugins
        .iter()
        .filter(|other| other.id != id)
        .cloned()
        .collect();
    prune_unreachable(&mut plugins);
    let next = PluginsLockfile {
        schema_version: LOCKFILE_SCHEMA_VERSION,
        generation: current.generation + 1,
        plugins,
    };
    lockfile::commit(&inner.state, &next)?;
    let (rollback_available, rollback_ids) = super::rollback_state(&inner.state);
    let list = inner.supervisor.apply(PluginChange {
        upserts: Vec::new(),
        removes: removed_ids(&current, &next),
        rollback_available,
        rollback_ids,
    })?;
    if let Err(error) = lockfile::collect_garbage(&inner.state) {
        eprintln!("Plugin cleanup skipped: {error:#}");
    }
    Ok(list)
}

pub(super) fn rollback(
    inner: &Arc<Inner>,
    _lock: InstallLock,
) -> Result<PluginsListResponse, PkgError> {
    let current = lockfile::load_current(&inner.state)?;
    let previous = lockfile::load_prev(&inner.state)?.ok_or_else(|| {
        PkgError::NotFound("There is no earlier plugin state to roll back to.".to_owned())
    })?;
    let config = read_config(&inner.state);
    let mut upserts = Vec::new();
    for entry in &previous.plugins {
        let unchanged = current
            .find(&entry.id)
            .is_some_and(|now| now.version == entry.version && now.commit_sha == entry.commit_sha);
        if unchanged {
            continue;
        }
        let plugin = lockfile::plugin_from_lock(
            &inner.state,
            entry,
            config.is_enabled(&entry.id),
            config.settings_for(&entry.id),
        )
        .map_err(|error| {
            PkgError::Conflict(format!(
                "The earlier state of {} is no longer complete: {error:#}",
                entry.id
            ))
        })?;
        probe::probe(&plugin).map_err(|error| {
            PkgError::Conflict(format!(
                "{} {} did not start: {error:#}",
                entry.id, entry.version
            ))
        })?;
        upserts.push(plugin);
    }
    let next = PluginsLockfile {
        schema_version: LOCKFILE_SCHEMA_VERSION,
        generation: current.generation + 1,
        plugins: previous.plugins.clone(),
    };
    lockfile::commit(&inner.state, &next)?;
    let (rollback_available, rollback_ids) = super::rollback_state(&inner.state);
    let list = inner.supervisor.apply(PluginChange {
        upserts,
        removes: removed_ids(&current, &next),
        rollback_available,
        rollback_ids,
    })?;
    if let Err(error) = lockfile::collect_garbage(&inner.state) {
        eprintln!("Plugin cleanup skipped: {error:#}");
    }
    Ok(list)
}

/// What a set of incoming and removed plugins does to the layouts and view
/// controls saved arrangements depend on.
pub(super) fn preview_change(
    inner: &Arc<Inner>,
    incoming: Vec<(String, PluginManifest, String)>,
    removed: Vec<String>,
) -> Result<PluginPreviewResponse, PkgError> {
    let plugins = inner.supervisor.plugins()?;
    let mut response = inner
        .supervisor
        .preview(PluginPreviewRequest {
            op: PluginPreviewOp::Enable,
            plugin_ids: Vec::new(),
            plan_id: None,
        })
        .map_err(|error| PkgError::Internal(error.to_string()))?;
    let touched: BTreeSet<String> = incoming
        .iter()
        .map(|(_, _, id)| id.clone())
        .chain(removed.iter().cloned())
        .collect();
    let mut gone_prefixes = Vec::new();
    for plugin in plugins
        .iter()
        .filter(|plugin| touched.contains(&plugin.id.to_string()))
    {
        gone_prefixes.push(format!("{}::", plugin.alias));
        if !plugin.manifest.sources.is_empty() {
            response.item_key_scheme_changes.push(plugin.id.to_string());
        }
    }
    let is_gone = |layout: &str| {
        gone_prefixes
            .iter()
            .any(|prefix| layout.starts_with(prefix))
    };
    response
        .proposed_layout_ids
        .retain(|layout| layout == GRID || !is_gone(layout));
    response
        .proposed_view_controls
        .retain(|layout, _| layout == GRID || !is_gone(layout));
    for (alias, manifest, id) in &incoming {
        let enabled = plugins
            .iter()
            .find(|plugin| plugin.id.to_string() == *id)
            .is_none_or(|plugin| plugin.enabled);
        if enabled {
            response.proposed_layout_ids.extend(
                manifest
                    .layouts
                    .iter()
                    .map(|layout| format!("{alias}::{}", layout.id)),
            );
        }
        if !manifest.sources.is_empty() && !response.item_key_scheme_changes.contains(id) {
            response.item_key_scheme_changes.push(id.clone());
        }
    }
    let existing: Vec<String> = touched
        .iter()
        .filter(|id| plugins.iter().any(|plugin| plugin.id.to_string() == **id))
        .cloned()
        .collect();
    if !existing.is_empty() {
        if let Ok(reach) = inner.supervisor.preview(PluginPreviewRequest {
            op: PluginPreviewOp::Disable,
            plugin_ids: existing,
            plan_id: None,
        }) {
            response.affected_dependents = reach.affected_dependents;
        }
    }
    response.blocked_by_dependents.clear();
    response.item_key_scheme_changes.sort();
    response.item_key_scheme_changes.dedup();
    Ok(response)
}

pub(super) fn preview_rollback(inner: &Arc<Inner>) -> Result<PluginPreviewResponse, PkgError> {
    let current = lockfile::load_current(&inner.state)?;
    let previous = lockfile::load_prev(&inner.state)?.ok_or_else(|| {
        PkgError::NotFound("There is no earlier plugin state to roll back to.".to_owned())
    })?;
    let mut incoming = Vec::new();
    for entry in &previous.plugins {
        let unchanged = current
            .find(&entry.id)
            .is_some_and(|now| now.version == entry.version && now.commit_sha == entry.commit_sha);
        if !unchanged {
            let manifest = lockfile::load_manifest(&inner.state, entry)
                .map_err(|error| PkgError::Conflict(error.to_string()))?;
            incoming.push((entry.alias.to_string(), manifest, entry.id.to_string()));
        }
    }
    preview_change(inner, incoming, removed_ids(&current, &previous))
}
