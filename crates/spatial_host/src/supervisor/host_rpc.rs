//! Owns permission-checked catalog and session host RPCs invoked by plugins
//! (`host.unproject`, session point mutations, local source approval, snapshots).

use std::thread;

use serde_json::Value;
use sha2::{Digest, Sha256};
use spatial_plugin_protocol::{
    CatalogSnapshotParams, EnsureLocalSourceParams, HostUnprojectParams, RpcError, RpcMessage,
    RpcRequest, RpcResponse, SessionPointsRemoveParams, SessionPointsUpsertParams,
};

use super::actor::{Actor, Command};

impl Actor {
    pub(super) fn host_unproject(&mut self, id: &str, request: RpcRequest) {
        let Ok(params) = serde_json::from_value::<HostUnprojectParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid host.unproject parameters",
                    ),
                ),
            );
            return;
        };
        let Some(catalog) = self.catalog.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
            return;
        };
        let plugin = &self.registry.plugins[id];
        let routed = catalog.unproject(
            id.to_owned(),
            plugin.worker_gen,
            plugin.manifest.permissions.catalog_read,
            request.id.clone(),
            params,
        );
        if !routed {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
        }
    }

    pub(super) fn host_session_points_upsert(&mut self, id: &str, request: RpcRequest) {
        let plugin = &self.registry.plugins[id];
        if !(plugin.enabled && plugin.manifest.permissions.session_points) {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::PERMISSION_DENIED,
                        "Plugin lacks `session_points` permission",
                    ),
                ),
            );
            return;
        }
        let Ok(params) = serde_json::from_value::<SessionPointsUpsertParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid host.session_points_upsert parameters",
                    ),
                ),
            );
            return;
        };
        let Some(catalog) = self.catalog.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
            return;
        };
        let routed = catalog.upsert_session_points(
            id.to_owned(),
            plugin.alias.to_string(),
            plugin.data_dir.clone(),
            plugin.worker_gen,
            request.id.clone(),
            params,
        );
        if !routed {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
        }
    }

    pub(super) fn host_session_points_remove(&mut self, id: &str, request: RpcRequest) {
        let plugin = &self.registry.plugins[id];
        if !(plugin.enabled && plugin.manifest.permissions.session_points) {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::PERMISSION_DENIED,
                        "Plugin lacks `session_points` permission",
                    ),
                ),
            );
            return;
        }
        let Ok(params) = serde_json::from_value::<SessionPointsRemoveParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid host.session_points_remove parameters",
                    ),
                ),
            );
            return;
        };
        let Some(catalog) = self.catalog.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
            return;
        };
        let routed = catalog.remove_session_points(
            id.to_owned(),
            plugin.worker_gen,
            request.id.clone(),
            params,
        );
        if !routed {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
        }
    }

    pub(super) fn host_ensure_local_source(&mut self, id: &str, request: RpcRequest) {
        let plugin = &self.registry.plugins[id];
        if !(plugin.enabled && plugin.manifest.permissions.manage_local_sources) {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::PERMISSION_DENIED,
                        "Plugin lacks `manage_local_sources` permission",
                    ),
                ),
            );
            return;
        }
        let Ok(params) = serde_json::from_value::<EnsureLocalSourceParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid host.ensure_local_source parameters",
                    ),
                ),
            );
            return;
        };
        let Some(catalog) = self.catalog.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
            return;
        };
        let plugin_label = if plugin.manifest.name.trim().is_empty() {
            plugin.alias.to_string()
        } else {
            plugin.manifest.name.clone()
        };
        let os_trusted = plugin.manifest.os_trusted();
        let perms_digest = permissions_digest(&plugin.manifest.permissions);
        let routed = catalog.ensure_local_source(
            id.to_owned(),
            plugin_label,
            os_trusted,
            perms_digest,
            plugin.manifest.permissions.manage_local_sources,
            plugin.worker_gen,
            request.id.clone(),
            params,
        );
        if !routed {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INVALID_PARAMS, "Unknown or expired session"),
                ),
            );
        }
    }

    pub(super) fn catalog_snapshot(&mut self, id: &str, request: RpcRequest) {
        let reply = |this: &mut Self, response| {
            let _ = this.packet(id, RpcMessage::Response(response), 0, Vec::new());
        };
        let plugin = &self.registry.plugins[id];
        if !(plugin.enabled && plugin.manifest.permissions.catalog_read) {
            reply(
                self,
                RpcResponse::err(request.id, RpcError::new(-32001, "access denied")),
            );
            return;
        }
        let generation = plugin.worker_gen;
        let params = if request.params.is_null() {
            Ok(CatalogSnapshotParams::default())
        } else {
            serde_json::from_value::<CatalogSnapshotParams>(request.params)
        };
        let Ok(params) = params else {
            reply(
                self,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid catalog snapshot parameters",
                    ),
                ),
            );
            return;
        };
        let Some(catalog) = self.catalog.clone() else {
            reply(self, RpcResponse::ok(request.id, Value::Null));
            return;
        };
        let Some(active) = self.active(id) else {
            return;
        };
        if active.catalog_reads >= 8 {
            reply(
                self,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Too many catalog reads"),
                ),
            );
            return;
        }
        active.catalog_reads += 1;
        let tx = self.tx.clone();
        let plugin_id = id.to_owned();
        let request_id = request.id;
        let failure_id = request_id.clone();
        let started = thread::Builder::new()
            .name("spatial-catalog-read".into())
            .spawn(move || {
                let result = catalog
                    .snapshot(params)
                    .and_then(|snapshot| Ok(serde_json::to_value(snapshot)?));
                let response = match result {
                    Ok(snapshot) => RpcResponse::ok(request_id, snapshot),
                    Err(error) => RpcResponse::err(
                        request_id,
                        RpcError::new(RpcError::INTERNAL_ERROR, error.to_string()),
                    ),
                };
                let _ = tx.send(Command::CatalogReady(plugin_id, generation, response));
            });
        if started.is_err() {
            self.active(id).expect("active worker").catalog_reads -= 1;
            reply(
                self,
                RpcResponse::err(
                    failure_id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Cannot start catalog read"),
                ),
            );
        }
    }
}

fn permissions_digest(permissions: &spatial_plugin_protocol::PluginPermissions) -> String {
    let bytes = serde_json::to_vec(permissions).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}
