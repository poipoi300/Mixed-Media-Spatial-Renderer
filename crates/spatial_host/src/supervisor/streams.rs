//! Owns session event broadcasts, GPU yield handshakes, and credit-based
//! source item streaming between workers and sessions.

use std::collections::{BTreeSet, VecDeque};
use std::sync::mpsc;
use std::time::Instant;

use serde_json::json;
use spatial_plugin_protocol::{PluginActivityNotice, RpcMessage, RpcNotification};

use crate::resources::HOST_SCHEDULER_ACTIVITY_ID;
use crate::transport::Packet;

use super::actor::Actor;
use super::client::Event;

pub(super) struct SourceListener {
    pub(super) plugin_id: String,
    pub(super) session: u64,
    pub(super) last_seq: Option<u64>,
    pub(super) generation: Option<u64>,
    pub(super) credits: u32,
    pub(super) pending_credits: u32,
    pub(super) queued: VecDeque<Event>,
}

pub(super) struct YieldWait {
    pub(super) request: u64,
    pub(super) remaining: BTreeSet<u64>,
}

impl YieldWait {
    pub(super) fn acknowledge(&mut self, viewer: u64, request: u64) {
        if request == self.request {
            self.remaining.remove(&viewer);
        }
    }
}

impl Actor {
    pub(super) fn release_source(&mut self, ingest: u64) {
        if let Some(source) = self.sources.remove(&ingest) {
            if let Some(generation) = source
                .generation
                .filter(|_| source.plugin_id == spatial_api::UrlCatalog::SOURCE_PLUGIN_ID)
            {
                self.source_releases
                    .insert((source.plugin_id, generation, ingest));
                self.flush_source_releases();
            }
        }
    }

    pub(super) fn flush_source_releases(&mut self) {
        for (id, generation, ingest) in std::mem::take(&mut self.source_releases) {
            let still_running = self
                .registry
                .plugins
                .get(&id)
                .is_some_and(|plugin| plugin.worker_gen == generation)
                && self.active(&id).is_some();
            if still_running
                && self
                    .packet(
                        &id,
                        RpcMessage::Notification(RpcNotification::new(
                            "source.release",
                            json!({"ingest_id": ingest}),
                        )),
                        0,
                        Vec::new(),
                    )
                    .is_err()
            {
                self.source_releases.insert((id, generation, ingest));
            }
        }
    }

    pub(super) fn remove_viewer(&mut self, session: u64) {
        self.viewers.remove(&session);
        for wait in self.yield_waits.values_mut() {
            wait.remaining.remove(&session);
        }
    }

    pub(super) fn record_activity(&mut self, id: &str, notice: PluginActivityNotice) {
        if let Some(request) = notice
            .yield_request
            .filter(|_| notice.busy_local_gpu && notice.local_gpu_shared)
        {
            self.yield_waits.insert(
                id.into(),
                YieldWait {
                    request,
                    remaining: self.viewers.clone(),
                },
            );
        } else {
            self.yield_waits.remove(id);
        }
        if notice == PluginActivityNotice::default() {
            self.activities.remove(id);
        } else {
            self.activities.insert(id.into(), notice.clone());
        }
        for &session in self.listeners.keys() {
            self.pending_activities
                .insert((session, id.into()), notice.clone());
        }
        self.flush_activities();
    }

    pub(super) fn flush_activities(&mut self) {
        self.pending_activities.retain(|(session, id), notice| {
            self.listeners.get(session).is_some_and(|(target, wake)| {
                match target.try_send(Event::Activity {
                    plugin_id: id.clone(),
                    generation: self
                        .registry
                        .plugins
                        .get(id)
                        .map_or(0, |plugin| plugin.worker_gen),
                    notice: notice.clone(),
                }) {
                    Ok(()) => {
                        wake.wake();
                        false
                    }
                    Err(mpsc::TrySendError::Full(_)) => true,
                    Err(mpsc::TrySendError::Disconnected(_)) => false,
                }
            })
        });
        let ready: Vec<_> = self
            .yield_waits
            .iter()
            .filter_map(|(id, wait)| {
                wait.remaining
                    .is_empty()
                    .then_some((id.clone(), wait.request))
            })
            .collect();
        let mut host_yield_acked = false;
        for (id, request) in ready {
            if id == HOST_SCHEDULER_ACTIVITY_ID {
                self.yield_waits.remove(&id);
                if let Some(scheduler) = self.scheduler.clone() {
                    scheduler.on_host_yield_ack(request, Instant::now());
                    host_yield_acked = true;
                }
            } else if self.send_yield_ack(&id, request) {
                self.yield_waits.remove(&id);
            }
        }
        if host_yield_acked {
            self.drain_broker_actions();
        }
    }

    pub(super) fn send_yield_ack(&mut self, id: &str, seq: u64) -> bool {
        self.enqueue_packet(
            id,
            Packet {
                message: RpcMessage::Notification(RpcNotification::new(
                    "host.yield_ack",
                    json!({"seq": seq}),
                )),
                msg_id: 0,
                attachments: Vec::new(),
            },
        )
    }

    pub(super) fn broadcast(&mut self, event: Event) {
        self.listeners
            .retain(|_, (target, wake)| match target.try_send(event.clone()) {
                Ok(()) => {
                    wake.wake();
                    true
                }
                Err(mpsc::TrySendError::Full(_)) => true,
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            });
    }

    pub(super) fn flush_credit(&mut self, ingest: u64) {
        let source = &self.sources[&ingest];
        let credits = source.pending_credits;
        let id = source.plugin_id.clone();
        let note = RpcNotification::new(
            "source.credit",
            json!({"ingest_id": ingest, "credits": credits}),
        );
        if self
            .packet(&id, RpcMessage::Notification(note), 0, Vec::new())
            .is_ok()
        {
            let source = self.sources.get_mut(&ingest).expect("source listener");
            source.credits = source.credits.saturating_add(credits);
            source.pending_credits = 0;
        }
    }

    pub(super) fn flush_sources(&mut self) {
        for source in self.sources.values_mut() {
            if let Some((target, wake)) = self.listeners.get(&source.session) {
                let mut sent = false;
                while let Some(event) = source.queued.pop_front() {
                    match target.try_send(event) {
                        Ok(()) => sent = true,
                        Err(mpsc::TrySendError::Full(event)) => {
                            source.queued.push_front(event);
                            break;
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => {
                            source.queued.clear();
                            break;
                        }
                    }
                }
                if sent {
                    wake.wake();
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Instant;

    use serde_json::{json, Value};
    use spatial_plugin_protocol::{RpcMessage, RpcNotification};

    use super::super::actor::Command;
    use super::super::test_support::{actor, writer, ID};
    use super::*;

    #[test]
    fn a_yield_wait_correlates_each_viewer_and_ignores_a_previous_request() {
        let mut wait = YieldWait {
            request: 11,
            remaining: BTreeSet::from([1, 2]),
        };
        wait.acknowledge(1, 10);
        assert_eq!(wait.remaining, BTreeSet::from([1, 2]));
        wait.acknowledge(1, 11);
        // A stream reattach for the same viewer does not acknowledge a second viewer.
        wait.acknowledge(1, 11);
        assert_eq!(wait.remaining, BTreeSet::from([2]));
        wait.acknowledge(2, 11);
        assert!(wait.remaining.is_empty());

        let mut next = YieldWait {
            request: 12,
            remaining: BTreeSet::from([1, 2]),
        };
        next.acknowledge(2, 11);
        next.acknowledge(2, 12);
        next.acknowledge(1, 12);
        assert!(next.remaining.is_empty());
    }

    #[test]
    fn source_credits_are_retried_without_crediting_an_unsent_packet() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 1);
        actor
            .packet(
                ID,
                RpcMessage::Notification(RpcNotification::new("test", Value::Null)),
                0,
                Vec::new(),
            )
            .unwrap();
        actor.command(Command::ListenSource(ID.into(), 1, 1));
        actor.command(Command::Credit(ID.into(), 1));
        actor.command(Command::Credit(ID.into(), 1));
        assert_eq!(actor.sources[&1].credits, 0);
        packets.try_recv().unwrap();

        actor.tick(Instant::now());
        let RpcMessage::Notification(note) = packets.try_recv().unwrap().message else {
            panic!("expected a credit notification");
        };
        assert_eq!(note.method, "source.credit");
        assert_eq!(note.params, json!({"ingest_id": 1, "credits": 2}));
        assert_eq!(actor.sources[&1].credits, 2);
        assert_eq!(actor.sources[&1].pending_credits, 0);
    }
}
