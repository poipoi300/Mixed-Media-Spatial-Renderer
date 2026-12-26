//! Owns outbound plugin call queueing, pumping, bounded packet buffering,
//! request cancellation, and transport connection handshakes.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use spatial_api::{CAPABILITY_REACTIVE_SESSIONS_V1, CAPABILITY_RESOURCE_SCHEDULER_V1};
use spatial_plugin_protocol::content::methods::*;
use spatial_plugin_protocol::{
    CancelParams, FrameKind, PluginHelloParams, RpcId, RpcMessage, RpcNotification, RpcRequest,
    SourceIngestParams, PROTOCOL_VERSION,
};

use crate::catalog::Attachments;
use crate::transport::{Event as TransportEvent, Packet};

use super::actor::{report, Actor, Call, InFlight, Reply};
use super::client::Failure;
use super::GRACE;

const MAX_QUEUED_CALLS: usize = 128;
const MAX_IN_FLIGHT: usize = 64;
const MAX_OUTBOUND_PACKETS: usize = 256;

impl Actor {
    pub(super) fn queue(&mut self, id: &str, call: Call) {
        let Some(plugin) = self.registry.plugins.get(id) else {
            report(
                call.reply,
                Err(Failure::NotEnabled(format!(
                    "Plugin {id} is unknown or disabled"
                ))),
            );
            return;
        };
        if !plugin.enabled {
            report(
                call.reply,
                Err(Failure::NotEnabled(format!(
                    "Plugin {id} is unknown or disabled"
                ))),
            );
            return;
        }
        if !plugin.manifest.has_host_worker() {
            report(
                call.reply,
                Err(Failure::Unavailable(format!(
                    "Plugin {id} has no host worker"
                ))),
            );
            return;
        }
        let worker = self.workers.get_mut(id).expect("known worker");
        if worker.not_responding() {
            report(
                call.reply,
                Err(Failure::Unavailable(worker.not_responding_reason())),
            );
            return;
        }
        if worker.waiting.len() >= MAX_QUEUED_CALLS {
            report(
                call.reply,
                Err(Failure::Unavailable("Plugin IPC queue is full".into())),
            );
            return;
        }
        worker.waiting.push_back(call);
        self.pump(id);
    }

    pub(super) fn pump(&mut self, id: &str) {
        self.flush_outbound_packets(id);
        loop {
            let worker = self.workers.get_mut(id).expect("known worker");
            let Some(active) = &worker.active else { return };
            if !active.ready || active.in_flight.len() >= MAX_IN_FLIGHT {
                return;
            }
            let enriching = active
                .in_flight
                .values()
                .any(|call| call.method == ENRICH_BATCH);
            let Some(index) = worker
                .waiting
                .iter()
                .position(|call| call.method != ENRICH_BATCH || !enriching)
            else {
                return;
            };
            let call = worker.waiting.remove(index).expect("queued call");
            if let Some(call) = self.send_call(id, call) {
                self.workers
                    .get_mut(id)
                    .expect("known worker")
                    .waiting
                    .insert(index, call);
                return;
            }
        }
    }

    pub(super) fn internal(&mut self, id: &str, method: &str, params: Value, reply: Reply) {
        self.internal_with_timeout(id, method, params, GRACE, reply);
    }

    pub(super) fn internal_with_timeout(
        &mut self,
        id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
        reply: Reply,
    ) {
        let request = self.next_id;
        self.next_id -= 1;
        let waiting = self.send_call(
            id,
            Call {
                id: request,
                method: method.into(),
                params,
                attachments: Vec::new(),
                grants: Vec::new(),
                timeout,
                reply,
                abandoned: Default::default(),
            },
        );
        debug_assert!(waiting.is_none());
    }

    pub(super) fn send_call(&mut self, id: &str, mut call: Call) -> Option<Call> {
        if call.abandoned.load(Ordering::Acquire) {
            return None;
        }
        let ingest = (call.method == SOURCE_INGEST)
            .then(|| serde_json::from_value::<SourceIngestParams>(call.params.clone()).ok())
            .flatten();
        if ingest
            .as_ref()
            .is_some_and(|params| !self.sources.contains_key(&params.ingest_id))
        {
            report(call.reply, Err(Failure::Cancelled));
            return None;
        }
        let packet = Packet {
            message: RpcMessage::Request(RpcRequest::new(call.id, &call.method, call.params)),
            msg_id: call.id,
            attachments: call.attachments,
        };
        let sent = match self.writer(id) {
            Some(writer) => writer.try_send(packet),
            None => Err(mpsc::TrySendError::Disconnected(packet)),
        };
        match sent {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(packet)) if matches!(call.reply, Reply::User(..)) => {
                let RpcMessage::Request(request) = packet.message else {
                    unreachable!()
                };
                call.params = request.params;
                call.attachments = packet.attachments;
                return Some(call);
            }
            // A worker too busy to read its queue is not broken: skip this
            // check and send the next one.
            Err(mpsc::TrySendError::Full(_)) if matches!(call.reply, Reply::Health) => {
                self.log(
                    id,
                    "Plugin IPC send queue is full; skipped a health check".into(),
                );
                self.missed_health_check(id, None);
                return None;
            }
            Err(_) => {
                let internal = !matches!(call.reply, Reply::User(..));
                report(
                    call.reply,
                    Err(Failure::Unavailable(
                        "Plugin IPC send queue is unavailable".into(),
                    )),
                );
                if internal {
                    self.reset(id, "Plugin IPC send queue is unavailable", true);
                }
                return None;
            }
        }
        if let Some(params) = ingest {
            if let Some(listener) = self.sources.get_mut(&params.ingest_id) {
                listener.credits = params.credit_window;
                listener.generation = Some(self.registry.plugins[id].worker_gen);
            }
        }
        if let Some(active) = self.active(id) {
            active.in_flight.insert(
                call.id,
                InFlight {
                    reply: call.reply,
                    method: call.method,
                    grants: call.grants,
                    deadline: Instant::now() + call.timeout,
                    cancelled: false,
                    abandoned: call.abandoned,
                },
            );
        }
        None
    }

    pub(super) fn writer(&mut self, id: &str) -> Option<&SyncSender<Packet>> {
        self.active(id)?.writer.as_ref()
    }

    pub(super) fn enqueue_packet(&mut self, id: &str, packet: Packet) -> bool {
        self.flush_outbound_packets(id);
        let Some(active) = self.active(id) else {
            return false;
        };
        if active.outbound_packets.is_empty() {
            if let Some(writer) = &active.writer {
                match writer.try_send(packet) {
                    Ok(()) => return true,
                    Err(mpsc::TrySendError::Full(packet)) => {
                        if active.outbound_packets.len() >= MAX_OUTBOUND_PACKETS {
                            return false;
                        }
                        active.outbound_packets.push_back(packet);
                        return true;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => return false,
                }
            }
            return false;
        }
        if active.outbound_packets.len() >= MAX_OUTBOUND_PACKETS {
            return false;
        }
        active.outbound_packets.push_back(packet);
        true
    }

    pub(super) fn flush_outbound_packets(&mut self, id: &str) {
        let Some(active) = self.active(id) else {
            return;
        };
        let Some(writer) = active.writer.as_ref() else {
            return;
        };
        while let Some(packet) = active.outbound_packets.pop_front() {
            match writer.try_send(packet) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(packet)) => {
                    active.outbound_packets.push_front(packet);
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    active.outbound_packets.clear();
                    break;
                }
            }
        }
    }

    pub(super) fn packet(
        &mut self,
        id: &str,
        message: RpcMessage,
        msg_id: u64,
        attachments: Attachments,
    ) -> Result<()> {
        self.writer(id)
            .context("Plugin IPC is disconnected")?
            .try_send(Packet {
                message,
                msg_id,
                attachments,
            })
            .map_err(|_| anyhow!("Plugin IPC is busy"))
    }

    /// Stops waiting for an in-flight request and asks the worker to cancel
    /// it, without waiting for the worker to confirm.
    pub(super) fn forget_in_flight(&mut self, id: &str, request: u64) {
        if let Some(active) = self.active(id) {
            active.in_flight.remove(&request);
        }
        let params = CancelParams {
            request_id: RpcId::Number(request),
        };
        let _ = self.enqueue_packet(
            id,
            Packet {
                message: RpcMessage::Notification(RpcNotification::new(
                    CANCEL_REQUEST,
                    json!(params),
                )),
                msg_id: 0,
                attachments: Vec::new(),
            },
        );
    }

    pub(super) fn cancel(&mut self, id: &str, request: u64, now: Instant) {
        let Some(worker) = self.workers.get_mut(id) else {
            return;
        };
        if let Some(index) = worker.waiting.iter().position(|call| call.id == request) {
            if let Some(call) = worker.waiting.remove(index) {
                report(call.reply, Err(Failure::Cancelled));
            }
            return;
        }
        let Some(call) = worker
            .active
            .as_mut()
            .and_then(|active| active.in_flight.get_mut(&request))
        else {
            return;
        };
        if call.cancelled {
            return;
        }
        call.cancelled = true;
        call.grants.clear();
        call.deadline = now + GRACE;
        let params = CancelParams {
            request_id: RpcId::Number(request),
        };
        let notification = RpcNotification::new(CANCEL_REQUEST, json!(params));
        let _ = self.packet(id, RpcMessage::Notification(notification), 0, Vec::new());
    }

    pub(super) fn io(&mut self, id: &str, event: TransportEvent) {
        if let TransportEvent::Log(line) = event {
            self.log(id, line);
            return;
        }
        let Some(active) = self.active(id) else {
            return;
        };
        match event {
            TransportEvent::Connected(writer) => {
                active.writer = Some(writer);
                let plugin = &self.registry.plugins[id];
                let params = PluginHelloParams {
                    protocol_version: PROTOCOL_VERSION,
                    host_version: env!("CARGO_PKG_VERSION").into(),
                    plugin_id: id.into(),
                    alias: plugin.alias.to_string(),
                    data_dir: plugin.data_dir.to_string_lossy().into(),
                    token: None,
                    host_capabilities: vec![
                        CAPABILITY_RESOURCE_SCHEDULER_V1.into(),
                        spatial_api::CAPABILITY_SEMANTIC_DISCOVERY.into(),
                        CAPABILITY_REACTIVE_SESSIONS_V1.into(),
                    ],
                };
                let timeout = self.workers[id].startup_timeout;
                self.internal_with_timeout(id, PLUGIN_HELLO, json!(params), timeout, Reply::Hello);
            }
            TransportEvent::Frame(frame) if frame.kind == FrameKind::JsonRpc => {
                match frame.decode_json_rpc() {
                    Ok(message) => self.rpc(id, message, frame.reservation.map(Arc::new)),
                    Err(error) => self.log(id, error.to_string()),
                }
            }
            TransportEvent::Frame(_) => {}
            TransportEvent::Closed(reason) => self.reset(id, &reason, true),
            TransportEvent::Log(_) => unreachable!(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;

    use serde_json::Value;
    use spatial_plugin_protocol::content::methods::{ENRICH_BATCH, PLUGIN_HEALTH};
    use spatial_plugin_protocol::RpcId;

    use super::super::actor::{Call, Reply};
    use super::super::test_support::{actor, request, writer, ID};
    use super::super::GRACE;

    #[test]
    fn one_pump_sends_all_eligible_calls_that_fit_and_retains_the_rest() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 2);
        let (tx, _rx) = mpsc::channel();
        for (id, method) in [
            (1, ENRICH_BATCH),
            (2, ENRICH_BATCH),
            (3, PLUGIN_HEALTH),
            (4, PLUGIN_HEALTH),
        ] {
            actor.queue(
                ID,
                Call {
                    id,
                    method: method.into(),
                    params: Value::Null,
                    attachments: Vec::new(),
                    grants: Vec::new(),
                    timeout: GRACE,
                    reply: Reply::User(tx.clone(), None),
                    abandoned: Default::default(),
                },
            );
        }
        actor.active(ID).unwrap().ready = true;
        actor.pump(ID);
        assert_eq!(request(packets.try_recv().unwrap()).id, RpcId::Number(1));
        assert_eq!(request(packets.try_recv().unwrap()).id, RpcId::Number(3));
        assert_eq!(
            actor.workers[ID]
                .waiting
                .iter()
                .map(|call| call.id)
                .collect::<Vec<_>>(),
            [2, 4]
        );

        actor.pump(ID);
        assert_eq!(request(packets.try_recv().unwrap()).id, RpcId::Number(4));
        assert!(packets.try_recv().is_err());
        assert_eq!(actor.workers[ID].waiting[0].id, 2);
    }
}
