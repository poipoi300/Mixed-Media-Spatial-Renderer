//! Owns inbound JSON-RPC message routing for plugin responses, host RPC
//! requests, and plugin notifications.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use spatial_api::{ActionJobStatus, ControlPanel, PluginStatus};
use spatial_plugin_protocol::content::{methods::*, ActionUpdate};
use spatial_plugin_protocol::{
    MemoryReservation, PluginActivityNotice, PluginConfigPanelParams, PluginHealthResult,
    PluginHelloResult, ReactivePanelUpdateParams, ResourcePauseResult, ResourceReclaimResult,
    RpcError, RpcMessage, RpcNotification, RpcResponse, SourceItemsBatchParams,
    PLUGIN_CAPABILITY_CONFIG_PANEL, PROTOCOL_VERSION,
};

use crate::transport::Packet;

use super::actor::{report, Actor, Reply};
use super::client::{decode, Event, Failure};

impl Actor {
    pub(super) fn rpc(
        &mut self,
        id: &str,
        message: RpcMessage,
        reservation: Option<Arc<MemoryReservation>>,
    ) {
        match message {
            RpcMessage::Response(response) if response.jsonrpc == "2.0" => {
                let Some(request) = response.id.as_u64() else {
                    return;
                };
                let Some(call) = self
                    .active(id)
                    .and_then(|active| active.in_flight.remove(&request))
                else {
                    // A late answer to a missed health check shows that the
                    // worker is responding again. A cancellation notice does
                    // not, and what a late answer reports is stale: the next
                    // check sets the status.
                    let late_health = self.active(id).is_some_and(|active| {
                        let position = active
                            .missed_requests
                            .iter()
                            .position(|&missed| missed == request);
                        position
                            .and_then(|index| active.missed_requests.remove(index))
                            .is_some()
                    });
                    let cancelled = response
                        .error
                        .as_ref()
                        .is_some_and(|error| error.code == RpcError::CANCELLED);
                    if late_health && !cancelled {
                        self.health_answered(id);
                    }
                    return;
                };
                if matches!(call.reply, Reply::User(..)) {
                    // A worker that answers a call, even a cancelled one, is
                    // not hung.
                    self.workers
                        .get_mut(id)
                        .expect("known worker")
                        .hung_restarts = 0;
                }
                let result = if call.cancelled {
                    Err(Failure::Cancelled)
                } else if let Some(error) = response.error {
                    Err(match error.code {
                        RpcError::CANCELLED => Failure::Cancelled,
                        RpcError::METHOD_NOT_FOUND => Failure::MethodNotFound(error.message),
                        RpcError::FRAME_TOO_LARGE => Failure::ResponseTooLarge(error.message),
                        RpcError::PERMISSION_DENIED
                        | RpcError::STALE_COORD_REVISION
                        | RpcError::UNPROJECT_UNSUPPORTED
                        | RpcError::INVALID_SOURCE_PATH
                        | RpcError::APPROVAL_REQUIRED
                        | RpcError::FRAME_NOT_CACHED => Failure::Protocol {
                            code: error.code,
                            message: error.message,
                        },
                        _ => Failure::Rejected(error.message),
                    })
                } else {
                    Ok(response.result.unwrap_or(Value::Null))
                };
                match call.reply {
                    Reply::Hello => match result.and_then(decode::<PluginHelloResult>) {
                        Ok(hello) if hello.protocol_version == PROTOCOL_VERSION => {
                            let crawler = hello.capabilities.iter().any(|capability| {
                                capability
                                    == spatial_plugin_protocol::PLUGIN_CAPABILITY_IMAGE_CRAWLER
                            });
                            let data = &self.registry.plugins[id].data_dir;
                            if let Err(error) = crate::discovery::mark_crawler(data, crawler) {
                                eprintln!("Cannot remember crawler capability of {id}: {error}");
                            }
                            if let Some(active) = self.active(id) {
                                active.capabilities = hello.capabilities.into_iter().collect();
                            }
                            self.configure(id);
                        }
                        _ => {
                            self.reset(id, "Plugin rejected protocol handshake", true);
                        }
                    },
                    Reply::Configure => {
                        let current = self.registry.plugins[id].config_rev;
                        let active = self.active(id).expect("configuring worker");
                        let revision = active.in_flight_config_rev.take().expect("sent revision");
                        if result.is_ok() {
                            active.configured_rev = Some(revision);
                        }
                        if revision != current {
                            self.configure(id);
                        } else if let Err(error) = result {
                            self.reset(id, &error.to_string(), true);
                        } else if active.configured_rev == Some(current) {
                            let wants_config_panel =
                                active.capabilities.contains(PLUGIN_CAPABILITY_CONFIG_PANEL);
                            active.ready = true;
                            let settings = {
                                let plugin =
                                    self.registry.plugins.get_mut(id).expect("known plugin");
                                plugin.status = PluginStatus::Running;
                                plugin.message = None;
                                plugin.settings.clone()
                            };
                            let configured = self.startup_timeout;
                            let worker = self.workers.get_mut(id).expect("known worker");
                            worker.startup_timeout = configured;
                            worker.capped_starts = 0;
                            self.bump_plugins_rev();
                            if wants_config_panel {
                                self.internal(
                                    id,
                                    PLUGIN_CONFIG_PANEL,
                                    json!(PluginConfigPanelParams { settings }),
                                    Reply::ConfigPanel {
                                        config_rev: current,
                                    },
                                );
                            }
                        }
                    }
                    Reply::ConfigPanel { config_rev } => {
                        if self
                            .registry
                            .plugins
                            .get(id)
                            .is_some_and(|plugin| plugin.config_rev == config_rev)
                        {
                            match result.and_then(decode::<ControlPanel>) {
                                Ok(panel) => {
                                    self.registry
                                        .dynamic_config_panels
                                        .insert(id.to_owned(), panel);
                                    self.bump_plugins_rev();
                                }
                                Err(error) => {
                                    self.log(id, format!("plugin.config_panel failed: {error}"));
                                }
                            }
                        }
                    }
                    Reply::ResourceReclaim {
                        worker_gen,
                        gpu_index,
                    } => {
                        match result.and_then(decode::<ResourceReclaimResult>) {
                            Ok(reclaim) => {
                                if let Some(scheduler) = self.scheduler.clone() {
                                    scheduler.complete_reclaim(
                                        id,
                                        worker_gen,
                                        gpu_index,
                                        reclaim,
                                        Instant::now(),
                                    );
                                }
                            }
                            Err(error) => {
                                self.fail_reclaim(id, worker_gen, gpu_index, &error.to_string());
                            }
                        }
                        self.drain_broker_actions();
                    }
                    Reply::ResourcePause { worker_gen, seq } => {
                        if let Some(scheduler) = self.scheduler.clone() {
                            match result.and_then(decode::<ResourcePauseResult>) {
                                Ok(paused) => {
                                    scheduler.complete_pause(
                                        id,
                                        worker_gen,
                                        seq,
                                        paused,
                                        Instant::now(),
                                    );
                                }
                                Err(error) => {
                                    scheduler.fail_pause(id, worker_gen, seq, error.to_string());
                                }
                            }
                        }
                        self.drain_broker_actions();
                    }
                    Reply::Health => {
                        if !matches!(result, Err(Failure::Cancelled)) {
                            self.health_answered(id);
                        }
                        match result.and_then(decode::<PluginHealthResult>) {
                            Ok(health) if self.active(id).is_some_and(|active| active.ready) => {
                                let plugin =
                                    self.registry.plugins.get_mut(id).expect("known plugin");
                                let status = if health.ok {
                                    PluginStatus::Running
                                } else {
                                    PluginStatus::Error
                                };
                                if plugin.status != status || plugin.message != health.message {
                                    plugin.status = status;
                                    plugin.message = health.message;
                                    self.bump_plugins_rev();
                                }
                            }
                            Ok(_) => {}
                            Err(error) => self.log(id, error.to_string()),
                        }
                    }
                    reply => report(reply, result),
                }
                self.pump(id);
            }
            RpcMessage::Notification(note) if note.jsonrpc == "2.0" => {
                self.notification(id, note, reservation)
            }
            RpcMessage::Request(request) if request.jsonrpc == "2.0" => {
                match request.method.as_str() {
                    "host.read_item" => self.read_item(id, request),
                    HOST_CATALOG_SNAPSHOT => self.catalog_snapshot(id, request),
                    HOST_RESOURCE_ACQUIRE => self.host_resource_acquire(id, request),
                    HOST_RESOURCE_UPDATE => self.host_resource_update(id, request),
                    HOST_RESOURCE_RENEW => self.host_resource_renew(id, request),
                    HOST_RESOURCE_RELEASE => self.host_resource_release(id, request),
                    HOST_RESOURCE_QUERY | "host.resource_snapshot" => {
                        self.host_resource_query(id, request)
                    }
                    HOST_UNPROJECT => self.host_unproject(id, request),
                    HOST_SESSION_POINTS_UPSERT => self.host_session_points_upsert(id, request),
                    HOST_SESSION_POINTS_REMOVE => self.host_session_points_remove(id, request),
                    HOST_ENSURE_LOCAL_SOURCE => self.host_ensure_local_source(id, request),
                    HOST_CHANNEL_PUBLISH => self.host_channel_publish(id, request),
                    CANCEL_REQUEST => {
                        let response = RpcResponse::ok(request.id.clone(), Value::Null);
                        self.handle_plugin_cancel(id, request.params);
                        let _ = self.enqueue_packet(
                            id,
                            Packet {
                                message: RpcMessage::Response(response),
                                msg_id: 0,
                                attachments: Vec::new(),
                            },
                        );
                    }
                    _ => {
                        let response = RpcResponse::err(
                            request.id,
                            RpcError::new(RpcError::METHOD_NOT_FOUND, "Unknown host RPC"),
                        );
                        let _ = self.enqueue_packet(
                            id,
                            Packet {
                                message: RpcMessage::Response(response),
                                msg_id: 0,
                                attachments: Vec::new(),
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn notification(
        &mut self,
        id: &str,
        note: RpcNotification,
        reservation: Option<Arc<MemoryReservation>>,
    ) {
        match note.method.as_str() {
            SOURCE_ITEMS => {
                let Ok(batch) = serde_json::from_value::<SourceItemsBatchParams>(note.params)
                else {
                    return;
                };
                let generation = self.registry.plugins[id].worker_gen;
                let Some(listener) = self.sources.get_mut(&batch.ingest_id) else {
                    return;
                };
                if listener.plugin_id != id
                    || listener.credits == 0
                    || listener.last_seq.is_some_and(|seq| seq >= batch.seq)
                {
                    return;
                }
                listener.credits -= 1;
                listener.last_seq = Some(batch.seq);
                listener.queued.push_back(Event::Source {
                    plugin_id: id.into(),
                    generation,
                    batch,
                    reservation,
                });
                self.flush_sources();
            }
            ACTION_UPDATE => {
                let Ok(update) = serde_json::from_value::<ActionUpdate>(note.params) else {
                    return;
                };
                let Some(listener) = self
                    .action_listeners
                    .get(&update.job_id)
                    .filter(|listener| listener.plugin_id == id)
                else {
                    return;
                };
                if update.state.status == ActionJobStatus::Unknown {
                    return;
                }
                let terminal = update.state.status != ActionJobStatus::Running;
                *listener.latest.lock().expect("action update") = Some(update.state);
                let _ = listener.wake.try_send(());
                if terminal {
                    self.action_listeners.remove(&update.job_id);
                }
            }
            PLUGIN_ACTIVITY => {
                if let Ok(mut notice) = serde_json::from_value::<PluginActivityNotice>(note.params)
                {
                    if !self
                        .registry
                        .plugins
                        .get(id)
                        .is_some_and(|plugin| plugin.manifest.permissions.gpu)
                    {
                        if let Some(demand) = &mut notice.resource_demand {
                            demand.vram_mib = 0;
                            demand.already_resident_vram_mib = 0;
                            demand.gpu_exclusive = false;
                        }
                    }
                    self.record_activity(id, notice);
                }
            }
            CANCEL_REQUEST => {
                self.handle_plugin_cancel(id, note.params);
            }
            HOST_REACTIVE_PANEL_UPDATE => {
                if let Ok(params) = serde_json::from_value::<ReactivePanelUpdateParams>(note.params)
                {
                    if let Some(catalog) = self.catalog.clone() {
                        catalog.reactive_panel_update(id.to_owned(), params);
                    }
                }
            }
            "plugin.log" => {
                if let (Some(level), Some(message)) = (
                    note.params["level"].as_str(),
                    note.params["message"].as_str(),
                ) {
                    self.log(id, format!("{level}: {message}"));
                }
            }
            _ => {}
        }
    }

    pub(super) fn reply_host_rpc(&mut self, id: &str, response: RpcResponse) {
        let _ = self.enqueue_packet(
            id,
            Packet {
                message: RpcMessage::Response(response),
                msg_id: 0,
                attachments: Vec::new(),
            },
        );
    }
}
