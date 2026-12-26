//! Owns administrative plugin mutations: enable/disable, restart,
//! live settings reconfiguration, lockfile publication, and plugin apply.

use std::collections::VecDeque;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use spatial_api::{PluginLogsResponse, PluginStatus};
use spatial_plugin_protocol::content::methods::*;
use spatial_plugin_protocol::{PluginConfigureParams, PluginsConfig, RpcMessage, RpcNotification};

use crate::registry::PluginChange;

use super::actor::{Actor, Admin, Reply, Worker};
use super::client::{CommitLock, PublishOutcome};

impl Actor {
    pub(super) fn admin(&mut self, op: Admin) -> Result<Value> {
        match op {
            Admin::List => return Ok(serde_json::to_value(self.registry.list())?),
            Admin::Preview(request, lock) => {
                let preview = match lock {
                    Some(lock) => self.registry.preview_locked(request, &lock)?,
                    None => self.registry.preview(request)?,
                };
                return Ok(serde_json::to_value(preview)?);
            }
            Admin::Reconcile(lock, rollback_available, rollback_ids) => {
                let change =
                    self.registry
                        .installed_change(&lock, rollback_available, rollback_ids)?;
                self.apply(change)?;
            }
            Admin::Enable(id, enabled, cascade) => {
                for affected in self.registry.enabled(&id, enabled, cascade)? {
                    if enabled {
                        let worker = self.workers.get_mut(&affected).expect("known worker");
                        worker.crashes.clear();
                        worker.retry();
                    } else if self
                        .registry
                        .plugins
                        .get(&affected)
                        .is_some_and(|plugin| plugin.manifest.has_host_worker())
                    {
                        self.reset(&affected, "Plugin disabled", false);
                    }
                    self.sync_viewer_modules_for(&affected);
                }
            }
            Admin::Restart(id) => {
                let (enabled, has_worker) = self
                    .registry
                    .plugins
                    .get(&id)
                    .map(|plugin| (plugin.enabled, plugin.manifest.has_host_worker()))
                    .context("Unknown or non-removable plugin")?;
                if !enabled {
                    bail!("Enable the plugin before restarting it")
                }
                if has_worker {
                    self.workers.get_mut(&id).expect("known worker").retry();
                    self.reset(&id, "Plugin restarted", false);
                }
                self.sync_viewer_modules_for(&id);
            }
            Admin::Config(id, values) => {
                self.registry.set_config(&id, values)?;
                if self.active(&id).is_some_and(|active| active.ready) {
                    self.configure(&id);
                }
                self.sync_viewer_modules_for(&id);
            }
            Admin::Apply(change) => self.apply(change)?,
            Admin::Logs(id) => {
                let state = self.workers.get(&id).context("Unknown plugin")?;
                return Ok(serde_json::to_value(PluginLogsResponse {
                    plugin_id: id,
                    lines: state.logs.iter().cloned().collect(),
                })?);
            }
        }
        self.bump_plugins_rev();
        Ok(serde_json::to_value(self.registry.list())?)
    }

    pub(super) fn publish_change(
        &mut self,
        mut change: PluginChange,
        commit: CommitLock,
    ) -> Result<PublishOutcome> {
        let _config_lock = crate::pkgmgr::lock::ConfigLock::acquire(self.registry.state_dir())?;
        let current = self.registry.read_live_config()?;
        if change
            .upserts
            .iter()
            .any(|plugin| current.settings_for(&plugin.id) != plugin.settings)
        {
            return Ok(PublishOutcome::ConfigChanged(current));
        }
        let (publication, rollback_available, rollback_ids) = commit()?;
        change.rollback_available = rollback_available;
        change.rollback_ids = rollback_ids;
        self.apply_with_config(change, current)?;
        Ok(PublishOutcome::Applied {
            plugins: self.registry.list(),
            publication,
        })
    }

    pub(super) fn apply(&mut self, change: PluginChange) -> Result<()> {
        let _config_lock = crate::pkgmgr::lock::ConfigLock::acquire(self.registry.state_dir())?;
        let current = self.registry.read_live_config()?;
        self.apply_with_config(change, current)
    }

    pub(super) fn apply_with_config(
        &mut self,
        mut change: PluginChange,
        current: PluginsConfig,
    ) -> Result<()> {
        self.registry.restore_bundled(&mut change);
        let leaving: Vec<String> = change
            .removes
            .iter()
            .cloned()
            .chain(
                change
                    .upserts
                    .iter()
                    .map(|plugin| plugin.id.to_string())
                    .filter(|id| self.registry.plugins.contains_key(id)),
            )
            .collect();
        for id in &leaving {
            if !self.registry.plugins.contains_key(id) {
                continue;
            }
            let notice = RpcNotification::new(PLUGIN_SHUTDOWN, json!({}));
            let _ = self.packet(id, RpcMessage::Notification(notice), 0, Vec::new());
            let reason = if change.removes.contains(id) {
                "Plugin uninstalled"
            } else {
                "Plugin updated"
            };
            self.reset(id, reason, false);
            if let Some(worker) = self.workers.get_mut(id) {
                worker.crashes.clear();
                worker.retry();
            }
        }
        self.registry.apply(&mut change, current)?;
        for id in &change.removes {
            self.workers.remove(id);
            self.activities.remove(id);
            self.channel_publish_windows.remove(id);
            if let Some(catalog) = &self.catalog {
                catalog.invalidate_plugin_approvals(id);
            }
        }
        for plugin in &change.upserts {
            self.workers
                .entry(plugin.id.to_string())
                .or_insert_with(|| Worker {
                    next_start: Instant::now(),
                    crashes: VecDeque::new(),
                    startup_timeout: self.startup_timeout,
                    capped_starts: 0,
                    hung_restarts: 0,
                    active: None,
                    waiting: VecDeque::new(),
                    logs: VecDeque::new(),
                });
        }
        self.sync_all_viewer_modules();
        self.bump_plugins_rev();
        Ok(())
    }

    pub(super) fn configure(&mut self, id: &str) {
        let plugin = &self.registry.plugins[id];
        let params = PluginConfigureParams {
            settings: plugin.settings.clone(),
            config_rev: plugin.config_rev,
        };
        let timeout = self.workers[id].startup_timeout;
        let active = self.active(id).expect("configuring worker");
        debug_assert!(active.in_flight_config_rev.is_none());
        active.in_flight_config_rev = Some(params.config_rev);
        active.ready = false;
        active.deadline = Instant::now() + timeout;
        active.missed_checks = 0;
        active.missed_requests.clear();
        let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
        plugin.status = PluginStatus::Starting;
        plugin.missed_health = None;
        self.internal_with_timeout(
            id,
            PLUGIN_CONFIGURE,
            json!(params),
            timeout,
            Reply::Configure,
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use serde_json::{json, Value};
    use spatial_api::{ControlValues, PluginStatus};
    use spatial_plugin_protocol::content::methods::PLUGIN_CONFIGURE;
    use spatial_plugin_protocol::{RpcMessage, RpcResponse};

    use super::super::actor::{Actor, Admin};
    use super::super::client::{CommitLock, PublishOutcome};
    use super::super::test_support::{actor, request, run_out_of_startup_time, writer, ID};
    use crate::registry::PluginChange;

    #[test]
    fn updating_a_plugin_gives_a_worker_that_never_finishes_starting_three_more_attempts() {
        // Four attempts grow the start-up time to the 80 s cap, and two more
        // run out of it, one short of being marked as not responding.
        let (_scratch, mut actor) = actor();
        // Installs and updates publish the new lockfile, then apply the change.
        let update = |actor: &mut Actor| {
            let change = PluginChange {
                upserts: vec![actor.registry.plugins[ID].clone()],
                removes: Vec::new(),
                rollback_available: false,
                rollback_ids: BTreeSet::new(),
            };
            let state = actor.registry.state_dir().to_path_buf();
            let commit: CommitLock = Box::new(move || {
                let lock = crate::pkgmgr::lockfile::load_current(&state)?;
                let publication = crate::pkgmgr::lockfile::commit(&state, &lock)?;
                Ok((publication, false, BTreeSet::new()))
            });
            let outcome = actor.publish_change(change, commit).unwrap();
            assert!(matches!(outcome, PublishOutcome::Applied { .. }));
        };
        run_out_of_startup_time(&mut actor, 6);
        assert_eq!(actor.workers[ID].capped_starts, 2);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);

        // After the update, it takes three more attempts at the cap, not one,
        // before it stops.
        update(&mut actor);
        assert_eq!(actor.workers[ID].capped_starts, 0);
        assert_eq!(actor.workers[ID].startup_timeout, Duration::from_secs(80));
        run_out_of_startup_time(&mut actor, 2);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
        run_out_of_startup_time(&mut actor, 1);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Error);

        // Updating a plugin that already stopped starts it again.
        update(&mut actor);
        actor.tick(actor.workers[ID].next_start);
        assert!(actor.active(ID).is_some());
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
    }

    #[test]
    fn latest_saved_config_is_confirmed_before_the_worker_becomes_ready() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 4);
        actor.configure(ID);
        let first = request(packets.try_recv().unwrap());
        let settings = ControlValues::from([(
            "mode".into(),
            spatial_api::ControlValue::Text("latest".into()),
        )]);
        actor
            .admin(Admin::Config(ID.into(), settings.clone()))
            .unwrap();

        assert!(!actor.active(ID).unwrap().ready);
        assert!(packets.try_recv().is_err());
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::ok(first.id, Value::Null)),
            None,
        );
        assert!(!actor.active(ID).unwrap().ready);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);

        let latest = request(packets.try_recv().unwrap());
        assert_eq!(latest.method, PLUGIN_CONFIGURE);
        assert_eq!(
            latest.params["config_rev"],
            actor.registry.plugins[ID].config_rev
        );
        assert_eq!(latest.params["settings"], json!(settings));
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::ok(latest.id, Value::Null)),
            None,
        );
        assert!(actor.active(ID).unwrap().ready);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Running);
    }
}
