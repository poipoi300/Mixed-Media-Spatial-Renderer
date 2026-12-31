//! Owns the bridge between the host resource scheduler broker and plugin
//! resource RPCs (`acquire`, `update`, `renew`, `release`, `query`, `pause`, `reclaim`).

use std::time::Instant;

use serde_json::{json, Value};
use spatial_plugin_protocol::content::methods::*;
use spatial_plugin_protocol::{
    CancelParams, PluginActivityNotice, ResourceAcquireParams, ResourceQueryParams,
    ResourceReclaimResult, ResourceReleaseParams, ResourceRenewParams, ResourceUpdateParams,
    RpcError, RpcId, RpcMessage, RpcNotification, RpcRequest, RpcResponse,
    PLUGIN_CAPABILITY_RESOURCE_PAUSE, PLUGIN_CAPABILITY_RESOURCE_RECLAIM,
};

use crate::resources::{
    AcquireCaller, AcquireOutcome, BrokerAction, HOST_SCHEDULER_ACTIVITY_ID,
    RECLAIM_TIMEOUT_COOLDOWN,
};
use crate::scheduler::Scheduler;
use crate::transport::Packet;

use super::actor::{Actor, Reply};

impl Actor {
    pub(super) fn drain_broker_actions(&mut self) {
        for _ in 0..16 {
            let Some(actions) = self
                .scheduler
                .as_ref()
                .map(Scheduler::drain_broker_actions)
                .filter(|actions| !actions.is_empty())
            else {
                break;
            };
            for action in actions {
                match action {
                    BrokerAction::ReplyAcquire {
                        plugin_id,
                        worker_gen,
                        rpc_id,
                        result,
                    } => {
                        if self
                            .registry
                            .plugins
                            .get(&plugin_id)
                            .is_some_and(|plugin| plugin.worker_gen == worker_gen)
                        {
                            self.reply_host_rpc(&plugin_id, RpcResponse::ok(rpc_id, json!(result)));
                        }
                    }
                    BrokerAction::SendReclaim {
                        plugin_id,
                        worker_gen,
                        params,
                        timeout,
                    } => {
                        let can_send = self
                            .registry
                            .plugins
                            .get(&plugin_id)
                            .is_some_and(|plugin| plugin.worker_gen == worker_gen)
                            && self.active(&plugin_id).is_some_and(|active| active.ready);
                        if can_send {
                            let gpu_index = params.gpu_index;
                            self.internal_with_timeout(
                                &plugin_id,
                                PLUGIN_RESOURCE_RECLAIM,
                                json!(params),
                                timeout,
                                Reply::ResourceReclaim {
                                    worker_gen,
                                    gpu_index,
                                },
                            );
                        } else {
                            self.fail_reclaim(
                                &plugin_id,
                                worker_gen,
                                params.gpu_index,
                                "Worker unavailable for reclaim",
                            );
                        }
                    }
                    BrokerAction::SendPause {
                        plugin_id,
                        worker_gen,
                        params,
                        timeout,
                    } => {
                        let can_send = self
                            .registry
                            .plugins
                            .get(&plugin_id)
                            .is_some_and(|plugin| plugin.worker_gen == worker_gen)
                            && self.active(&plugin_id).is_some();
                        if can_send {
                            let seq = params.seq;
                            self.internal_with_timeout(
                                &plugin_id,
                                PLUGIN_RESOURCE_PAUSE,
                                json!(params),
                                timeout,
                                Reply::ResourcePause { worker_gen, seq },
                            );
                        } else if let Some(scheduler) = self.scheduler.clone() {
                            scheduler.fail_pause(
                                &plugin_id,
                                worker_gen,
                                params.seq,
                                "Worker unavailable for pause".into(),
                            );
                        }
                    }
                    BrokerAction::SendResume {
                        plugin_id,
                        worker_gen,
                        params,
                    } => {
                        if self
                            .registry
                            .plugins
                            .get(&plugin_id)
                            .is_some_and(|plugin| plugin.worker_gen == worker_gen)
                            && self.active(&plugin_id).is_some()
                        {
                            let _ = self.enqueue_packet(
                                &plugin_id,
                                Packet {
                                    message: RpcMessage::Notification(RpcNotification::new(
                                        PLUGIN_RESOURCE_RESUME,
                                        json!(params),
                                    )),
                                    msg_id: 0,
                                    attachments: Vec::new(),
                                },
                            );
                        }
                    }
                    BrokerAction::ResetPlugin {
                        plugin_id,
                        worker_gen,
                        reason,
                    } => {
                        if self
                            .registry
                            .plugins
                            .get(&plugin_id)
                            .is_some_and(|plugin| plugin.worker_gen == worker_gen)
                            && self.active(&plugin_id).is_some()
                        {
                            self.reset(&plugin_id, &reason, true);
                        }
                    }
                    BrokerAction::SetHostYield { notice } => {
                        self.record_activity(HOST_SCHEDULER_ACTIVITY_ID, notice);
                    }
                    BrokerAction::ClearHostYield => {
                        self.record_activity(
                            HOST_SCHEDULER_ACTIVITY_ID,
                            PluginActivityNotice::default(),
                        );
                    }
                }
            }
        }
    }

    pub(super) fn fail_reclaim(
        &mut self,
        plugin_id: &str,
        worker_gen: u64,
        gpu_index: u16,
        reason: &str,
    ) {
        let Some(scheduler) = self.scheduler.clone() else {
            return;
        };
        let snapshot = scheduler.resources_snapshot(gpu_index);
        let (retained_vram_mib, retained_ram_mib) = snapshot
            .retained_caches
            .iter()
            .find(|entry| entry.plugin_id == plugin_id && entry.gpu_index == gpu_index)
            .map_or((0, 0), |entry| {
                (entry.retained_vram_mib, entry.retained_ram_mib)
            });
        scheduler.complete_reclaim(
            plugin_id,
            worker_gen,
            gpu_index,
            ResourceReclaimResult {
                released_vram_mib: 0,
                retained_vram_mib,
                retained_ram_mib,
                retry_after_ms: Some(RECLAIM_TIMEOUT_COOLDOWN.as_millis() as u64),
                message: Some(reason.to_owned()),
            },
            Instant::now(),
        );
    }

    pub(super) fn acquire_caller(&mut self, id: &str, rpc_id: RpcId) -> Option<AcquireCaller> {
        let plugin = self.registry.plugins.get(id)?;
        let alias = plugin.alias.to_string();
        let worker_gen = plugin.worker_gen;
        let can_gpu = plugin.manifest.permissions.gpu;
        let (can_pause, can_reclaim) = self.active(id).map_or((false, false), |active| {
            (
                active
                    .capabilities
                    .contains(PLUGIN_CAPABILITY_RESOURCE_PAUSE),
                active
                    .capabilities
                    .contains(PLUGIN_CAPABILITY_RESOURCE_RECLAIM),
            )
        });
        Some(AcquireCaller {
            plugin_id: id.to_owned(),
            alias,
            worker_gen,
            rpc_id,
            can_gpu,
            can_pause,
            can_reclaim,
        })
    }

    pub(super) fn host_resource_acquire(&mut self, id: &str, request: RpcRequest) {
        let Some(scheduler) = self.scheduler.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Resource scheduler unavailable"),
                ),
            );
            return;
        };
        let Ok(mut params) = serde_json::from_value::<ResourceAcquireParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid resource acquire parameters",
                    ),
                ),
            );
            return;
        };
        if params.session.is_none() {
            if let Some(session_id) = params.session_id.as_deref() {
                params.session = self
                    .catalog
                    .as_ref()
                    .and_then(|catalog| catalog.session_numeric_id(session_id));
            }
        }
        let Some(caller) = self.acquire_caller(id, request.id.clone()) else {
            return;
        };
        match scheduler.acquire_resource(caller, params, Instant::now()) {
            Ok(AcquireOutcome::Immediate(result)) => {
                self.reply_host_rpc(id, RpcResponse::ok(request.id, json!(result)));
            }
            Ok(AcquireOutcome::Pending) => {}
            Err(error) => {
                self.reply_host_rpc(
                    id,
                    RpcResponse::err(request.id, RpcError::new(error.code, error.message)),
                );
            }
        }
        self.drain_broker_actions();
    }

    pub(super) fn host_resource_update(&mut self, id: &str, request: RpcRequest) {
        let Some(scheduler) = self.scheduler.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Resource scheduler unavailable"),
                ),
            );
            return;
        };
        let Ok(params) = serde_json::from_value::<ResourceUpdateParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid resource update parameters",
                    ),
                ),
            );
            return;
        };
        let Some(caller) = self.acquire_caller(id, request.id.clone()) else {
            return;
        };
        match scheduler.update_resource(caller, params, Instant::now()) {
            Ok(AcquireOutcome::Immediate(result)) => {
                self.reply_host_rpc(id, RpcResponse::ok(request.id, json!(result)));
            }
            Ok(AcquireOutcome::Pending) => {}
            Err(error) => {
                self.reply_host_rpc(
                    id,
                    RpcResponse::err(request.id, RpcError::new(error.code, error.message)),
                );
            }
        }
        self.drain_broker_actions();
    }

    pub(super) fn host_resource_renew(&mut self, id: &str, request: RpcRequest) {
        let Some(scheduler) = self.scheduler.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Resource scheduler unavailable"),
                ),
            );
            return;
        };
        let Ok(params) = serde_json::from_value::<ResourceRenewParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid resource renew parameters",
                    ),
                ),
            );
            return;
        };
        let worker_gen = self.registry.plugins[id].worker_gen;
        let result = scheduler.renew_resource(id, worker_gen, params, Instant::now());
        self.reply_host_rpc(id, RpcResponse::ok(request.id, json!(result)));
    }

    pub(super) fn host_resource_release(&mut self, id: &str, request: RpcRequest) {
        let Some(scheduler) = self.scheduler.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Resource scheduler unavailable"),
                ),
            );
            return;
        };
        let params = if request.params.is_null() {
            Ok(ResourceReleaseParams::default())
        } else {
            serde_json::from_value::<ResourceReleaseParams>(request.params)
        };
        let Ok(params) = params else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid resource release parameters",
                    ),
                ),
            );
            return;
        };
        let plugin = &self.registry.plugins[id];
        let alias = plugin.alias.to_string();
        let worker_gen = plugin.worker_gen;
        let can_reclaim = self.active(id).is_some_and(|active| {
            active
                .capabilities
                .contains(PLUGIN_CAPABILITY_RESOURCE_RECLAIM)
        });
        let result = scheduler.release_resource_with_caps(
            id,
            &alias,
            worker_gen,
            can_reclaim,
            params,
            Instant::now(),
        );
        self.reply_host_rpc(id, RpcResponse::ok(request.id, json!(result)));
        self.drain_broker_actions();
    }

    pub(super) fn host_resource_query(&mut self, id: &str, request: RpcRequest) {
        let Some(scheduler) = self.scheduler.clone() else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::INTERNAL_ERROR, "Resource scheduler unavailable"),
                ),
            );
            return;
        };
        let params = if request.params.is_null() {
            Ok(ResourceQueryParams::default())
        } else {
            serde_json::from_value::<ResourceQueryParams>(request.params)
        };
        let Ok(params) = params else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid resource query parameters",
                    ),
                ),
            );
            return;
        };
        match scheduler.query_resources(Some(id), params, Instant::now()) {
            Ok(result) => self.reply_host_rpc(id, RpcResponse::ok(request.id, json!(result))),
            Err(error) => self.reply_host_rpc(
                id,
                RpcResponse::err(request.id, RpcError::new(error.code, error.message)),
            ),
        }
    }

    pub(super) fn handle_plugin_cancel(&mut self, id: &str, params: Value) {
        let Ok(cancel) = serde_json::from_value::<CancelParams>(params) else {
            return;
        };
        let Some(worker_gen) = self
            .registry
            .plugins
            .get(id)
            .map(|plugin| plugin.worker_gen)
        else {
            return;
        };
        if let Some(scheduler) = self.scheduler.clone() {
            scheduler.cancel_waiter(id, worker_gen, &cancel.request_id, Instant::now());
            self.drain_broker_actions();
        }
        if let Some(catalog) = self.catalog.clone() {
            catalog.cancel_host_rpc(id.to_owned(), worker_gen, cancel.request_id);
        }
    }
}
