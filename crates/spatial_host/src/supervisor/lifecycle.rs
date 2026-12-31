//! Owns the worker lifecycle state machine: periodic ticks, process launch,
//! slow-start timeout backoff, hung-cancellation restarts, and crash-loop resets.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use spatial_api::PluginStatus;
use spatial_plugin_protocol::content::methods::*;
use spatial_plugin_protocol::PluginActivityNotice;

use crate::transport;

use super::actor::{report, Active, Actor, Command, Reply};
use super::client::{Event, Failure};
use super::health::HEALTH_INTERVAL;

pub(super) const RESTART_DELAY: Duration = Duration::from_millis(250);
pub(super) const CRASH_WINDOW: Duration = Duration::from_secs(60);
/// A worker that keeps starting slowly gets up to this many times the
/// configured startup timeout.
pub(super) const MAX_STARTUP_GROWTH: u32 = 16;
/// A worker whose start-up runs out of the longest start-up time this many
/// times since it was last ready is not responding: it waits for the user to
/// restart, re-enable or update it.
pub(super) const MAX_CAPPED_STARTS: u32 = 3;
/// A worker restarted this many times in a row because it did not answer the
/// cancellation of a timed-out or abandoned call, without answering a call in
/// between, is not responding: it waits for the user to restart, re-enable or
/// update it.
pub(super) const MAX_HUNG_RESTARTS: u32 = 3;

impl Actor {
    pub(super) fn tick(&mut self, now: Instant) {
        if let Some(wake) = &self.broker_wake {
            wake.clear();
        }
        if let Some(scheduler) = self.scheduler.clone() {
            scheduler.expire_leases(now);
        }
        self.drain_broker_actions();
        self.flush_activities();
        self.flush_source_releases();
        self.flush_sources();
        self.prune_channel_windows(now);
        let pending: Vec<_> = self
            .sources
            .iter()
            .filter(|(_, source)| source.pending_credits > 0)
            .map(|(&ingest, _)| ingest)
            .collect();
        for ingest in pending {
            self.flush_credit(ingest);
        }
        let ids: Vec<_> = self.workers.keys().cloned().collect();
        for id in ids {
            let plugin = &self.registry.plugins[&id];
            if !plugin.enabled || !plugin.manifest.has_host_worker() {
                continue;
            }
            if self.active(&id).is_none() {
                let worker = &self.workers[&id];
                if !worker.not_responding() && worker.next_start <= now {
                    self.start(&id);
                }
                continue;
            }
            self.flush_outbound_packets(&id);
            let active = self.active(&id).expect("active plugin");
            let exit = match active.process.exited() {
                Ok(Some(status)) => Some(format!("Plugin exited with {status}")),
                Err(error) => Some(error.to_string()),
                Ok(None) => None,
            };
            let slow = !active.ready && now >= active.deadline;
            if let Some(reason) = exit {
                self.reset(&id, &reason, true);
                continue;
            }
            if slow {
                self.restart_slow_start(&id);
                continue;
            }
            let mut pause_timeouts = Vec::new();
            let mut reclaim_timeouts = Vec::new();
            let mut health_timeouts = Vec::new();
            let mut expired = Vec::new();
            for (&req_id, call) in &active.in_flight {
                let due = now >= call.deadline
                    || (!call.cancelled && call.abandoned.load(Ordering::Acquire));
                if !due {
                    continue;
                }
                match &call.reply {
                    Reply::ResourcePause { worker_gen, seq } => {
                        pause_timeouts.push((req_id, *worker_gen, *seq));
                    }
                    Reply::ResourceReclaim {
                        worker_gen,
                        gpu_index,
                    } => {
                        reclaim_timeouts.push((req_id, *worker_gen, *gpu_index));
                    }
                    Reply::Health => health_timeouts.push(req_id),
                    _ => expired.push((req_id, call.cancelled)),
                }
            }
            for (req_id, worker_gen, seq) in pause_timeouts {
                if let Some(active) = self.active(&id) {
                    active.in_flight.remove(&req_id);
                }
                if let Some(scheduler) = self.scheduler.clone() {
                    scheduler.fail_pause(
                        &id,
                        worker_gen,
                        seq,
                        "Plugin failed to pause GPU resources within deadline".into(),
                    );
                }
                self.drain_broker_actions();
            }
            for (req_id, worker_gen, gpu_index) in reclaim_timeouts {
                self.forget_in_flight(&id, req_id);
                self.fail_reclaim(&id, worker_gen, gpu_index, "Plugin reclaim timed out");
            }
            // A missed health check means the worker is busy or slow, not that
            // it crashed: it keeps running and the crash-loop guard ignores it.
            for req_id in health_timeouts {
                self.forget_in_flight(&id, req_id);
                self.log(&id, "Plugin did not answer a health check in time".into());
                self.missed_health_check(&id, Some(req_id));
            }
            if self.active(&id).is_none() {
                continue;
            }
            // A live worker that ignores a cancellation is busy or hung, not
            // crashed: restart it to recover, but keep the crash-loop guard
            // and crash attribution out of it. The expired calls timed out.
            if expired.iter().any(|(_, cancelled)| *cancelled) {
                let active = self.active(&id).expect("active plugin");
                for (request, _) in expired {
                    if let Some(call) = active.in_flight.remove(&request) {
                        report(call.reply, Err(Failure::TimedOut));
                    }
                }
                self.restart_hung(&id);
                continue;
            }
            let active = self.active(&id).expect("active plugin");
            let check = active.ready && now >= active.next_check;
            if check {
                active.next_check = now + HEALTH_INTERVAL;
            }
            for (request, _) in expired {
                self.cancel(&id, request, now);
            }
            if check {
                self.internal(&id, PLUGIN_HEALTH, json!({}), Reply::Health);
            }
            self.pump(&id);
        }
        self.drain_broker_actions();
    }

    pub(super) fn start(&mut self, id: &str) {
        let plugin = &self.registry.plugins[id];
        if !plugin.manifest.supports_current_platform() {
            self.set_error(id, "Plugin does not support this platform");
            return;
        }
        if let Some(reason) = self.registry.dependency_error(plugin) {
            self.set_error(id, &reason);
            return;
        }
        let origin = self.registry.origin(id);
        {
            let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
            plugin.worker_gen += 1;
            plugin.status = PluginStatus::Starting;
            plugin.message = None;
            plugin.missed_health = None;
        }
        let generation = self.registry.plugins[id].worker_gen;
        self.bump_plugins_rev();
        let plugin = &self.registry.plugins[id];
        let tx = self.tx.clone();
        let key = id.to_owned();
        let emit =
            Arc::new(move |event| tx.send(Command::Io(key.clone(), generation, event)).is_ok());
        match transport::spawn(plugin, origin, emit) {
            Ok(process) => {
                let worker = self.workers.get_mut(id).expect("known worker");
                let now = Instant::now();
                worker.active = Some(Active {
                    process,
                    writer: None,
                    outbound_packets: VecDeque::new(),
                    capabilities: BTreeSet::new(),
                    ready: false,
                    configured_rev: None,
                    in_flight_config_rev: None,
                    deadline: now + worker.startup_timeout,
                    next_check: now + HEALTH_INTERVAL,
                    missed_checks: 0,
                    missed_requests: VecDeque::new(),
                    in_flight: BTreeMap::new(),
                    reads: 0,
                    catalog_reads: 0,
                });
            }
            Err(error) => self.reset(id, &error.to_string(), true),
        }
    }

    /// A worker still running when its startup time ran out may be slow rather
    /// than broken. It restarts with twice the time, up to a limit, and never
    /// counts towards the crash-loop guard, so a busy machine cannot disable
    /// it. Queued calls wait for the restart, as after a crash, until even the
    /// longest startup time has run out. Once that has happened
    /// `MAX_CAPPED_STARTS` times, the worker is stopped instead and the plugin
    /// shows as not responding until the user restarts, re-enables or updates
    /// it.
    pub(super) fn restart_slow_start(&mut self, id: &str) {
        let configured = self.startup_timeout;
        let worker = self.workers.get_mut(id).expect("known worker");
        let spent = worker.startup_timeout;
        worker.startup_timeout = next_startup_timeout(spent, configured);
        if spent == worker.startup_timeout {
            worker.capped_starts += 1;
            for call in worker.waiting.drain(..) {
                report(
                    call.reply,
                    Err(Failure::Unavailable(format!(
                        "Plugin did not start within {spent:?}"
                    ))),
                );
            }
        }
        if worker.not_responding() {
            self.stop_not_responding(id, &format!("Plugin did not start within {spent:?}"));
            return;
        }
        let reason = format!(
            "Plugin did not start within {spent:?}; retrying with {:?}",
            worker.startup_timeout
        );
        self.reset(id, &reason, false);
    }

    pub(super) fn set_error(&mut self, id: &str, reason: &str) {
        let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
        plugin.status = PluginStatus::Error;
        plugin.message = Some(reason.into());
        plugin.missed_health = None;
        self.bump_plugins_rev();
        let worker = self.workers.get_mut(id).expect("known worker");
        worker.next_start = Instant::now() + Duration::from_secs(2);
        for call in worker.waiting.drain(..) {
            report(call.reply, Err(Failure::Unavailable(reason.into())));
        }
    }

    /// A live worker that did not answer the cancellation of a timed-out or
    /// abandoned call is busy or hung, not crashed: it restarts without counting towards the
    /// crash-loop guard. After `MAX_HUNG_RESTARTS` such restarts with no call
    /// answered in between, it is stopped instead and the plugin shows as not
    /// responding until the user restarts, re-enables or updates it.
    pub(super) fn restart_hung(&mut self, id: &str) {
        let worker = self.workers.get_mut(id).expect("known worker");
        worker.hung_restarts += 1;
        if !worker.not_responding() {
            self.reset(
                id,
                "Plugin did not respond to cancellation; restarting",
                false,
            );
            return;
        }
        self.stop_not_responding(id, "Plugin did not respond to cancellation");
    }

    /// Stops a worker that kept hanging, without counting a crash, and shows
    /// the plugin as not responding until the user retries it.
    pub(super) fn stop_not_responding(&mut self, id: &str, reason: &str) {
        let message = self.workers[id].not_responding_reason();
        self.reset(id, reason, false);
        self.log(id, message.clone());
        self.set_error(id, &message);
    }

    pub(super) fn reset(&mut self, id: &str, reason: &str, crashed: bool) {
        self.action_listeners
            .retain(|_, listener| listener.plugin_id != id);
        self.log(id, reason.to_owned());
        self.sources.retain(|_, source| source.plugin_id != id);
        let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
        let worker = self.workers.get_mut(id).expect("known worker");
        let active = worker.active.take();
        let attributed = crashed
            && active.as_ref().is_some_and(|active| {
                active
                    .in_flight
                    .values()
                    .filter(|call| {
                        call.method == ENRICH_BATCH
                            && !call.cancelled
                            && !call.abandoned.load(Ordering::Acquire)
                    })
                    .count()
                    == 1
            });
        if let Some(active) = active {
            for (_, call) in active.in_flight {
                let error = if crashed {
                    Failure::Crashed {
                        attributed: attributed
                            && call.method == ENRICH_BATCH
                            && !call.cancelled
                            && !call.abandoned.load(Ordering::Acquire),
                        reason: reason.into(),
                    }
                } else {
                    Failure::Unavailable(reason.into())
                };
                report(call.reply, Err(error));
            }
        }
        let now = Instant::now();
        let disabled = crashed && !attributed && record_crash(&mut worker.crashes, now);
        let generation = plugin.worker_gen;
        plugin.status = if crashed {
            PluginStatus::Crashed
        } else if plugin.enabled {
            PluginStatus::Starting
        } else {
            PluginStatus::Disabled
        };
        plugin.message = Some(reason.into());
        plugin.missed_health = None;
        worker.next_start = now + RESTART_DELAY;
        if disabled {
            let message = "Plugin disabled after five crashes in 60 seconds";
            let persistence = self.registry.enabled(id, false, true);
            if let Err(error) = &persistence {
                self.registry
                    .plugins
                    .get_mut(id)
                    .expect("known plugin")
                    .enabled = false;
                self.log(id, format!("Could not persist crash tombstone: {error}"));
            }
            if let Ok(affected) = persistence {
                for dependent in affected.into_iter().filter(|dependent| dependent != id) {
                    self.reset(
                        &dependent,
                        "Dependency disabled after repeated crashes",
                        false,
                    );
                }
            }
            self.set_error(id, message);
        } else if !plugin.enabled {
            for call in worker.waiting.drain(..) {
                report(call.reply, Err(Failure::Unavailable(reason.into())));
            }
        }
        if !self.registry.plugins[id].enabled {
            self.registry.dynamic_config_panels.remove(id);
        }
        self.bump_plugins_rev();
        if let Some(scheduler) = self.scheduler.clone() {
            scheduler.evict_plugin_resources(id, generation, now);
        }
        self.drain_broker_actions();
        self.broadcast(Event::Restarted {
            plugin_id: id.into(),
            generation,
        });
        self.record_activity(id, PluginActivityNotice::default());
    }
}

fn next_startup_timeout(spent: Duration, configured: Duration) -> Duration {
    (spent * 2).min(configured * MAX_STARTUP_GROWTH)
}

fn record_crash(crashes: &mut VecDeque<Instant>, now: Instant) -> bool {
    while crashes
        .front()
        .is_some_and(|first| now.duration_since(*first) >= CRASH_WINDOW)
    {
        crashes.pop_front();
    }
    crashes.push_back(now);
    crashes.len() >= 5
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant};

    use serde_json::{json, Value};
    use spatial_api::PluginStatus;
    use spatial_plugin_protocol::content::methods::{CANCEL_REQUEST, ENRICH_BATCH};
    use spatial_plugin_protocol::{RpcMessage, RpcResponse};

    use super::super::actor::{Actor, Admin, Call};
    use super::super::client::{CallResult, Failure};
    use super::super::test_support::{
        actor, ready, request, run_out_of_startup_time, user_call, writer, ID,
    };
    use super::super::GRACE;
    use super::*;
    use crate::transport::Packet;

    #[test]
    fn a_slow_start_doubles_the_startup_timeout_up_to_sixteen_times_the_configured_one() {
        let configured = Duration::from_secs(5);
        let mut timeout = configured;
        let mut seen = vec![];
        for _ in 0..6 {
            timeout = next_startup_timeout(timeout, configured);
            seen.push(timeout.as_secs());
        }
        assert_eq!(seen, [10, 20, 40, 80, 80, 80]);
    }

    #[test]
    fn a_worker_that_keeps_starting_slowly_is_retried_without_counting_crashes() {
        // The fixture worker stays alive and never greets the host.
        let (_scratch, mut actor) = actor();
        let (reply, replies) = mpsc::channel();
        actor
            .workers
            .get_mut(ID)
            .unwrap()
            .waiting
            .push_back(user_call(reply));
        let mut timeouts = vec![];
        for attempt in 1..=6 {
            let deadline = actor.active(ID).expect("a started worker").deadline;
            actor.tick(deadline);
            let worker = &actor.workers[ID];
            assert!(worker.active.is_none() && worker.crashes.is_empty());
            let plugin = &actor.registry.plugins[ID];
            assert!(plugin.enabled);
            assert_eq!(plugin.status, PluginStatus::Starting);
            timeouts.push(worker.startup_timeout.as_secs());
            // The queued call waits until even the longest startup time ran out.
            match replies.try_recv() {
                Err(_) => assert_ne!(attempt, 5),
                Ok(result) => {
                    assert_eq!(attempt, 5);
                    assert!(matches!(result, Err(Failure::Unavailable(_))));
                }
            }
            let restart = worker.next_start;
            actor.tick(restart);
        }
        assert_eq!(timeouts, [10, 20, 40, 80, 80, 80]);

        // The next start gets all of the grown time, and succeeding resets it.
        let packets = writer(&mut actor, 4);
        let before = Instant::now();
        actor.configure(ID);
        let configure = request(packets.try_recv().unwrap());
        let call = &actor.active(ID).unwrap().in_flight[&configure.id.as_u64().unwrap()];
        assert!(call.deadline >= before + Duration::from_secs(80));
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::ok(configure.id, Value::Null)),
            None,
        );
        assert!(actor.active(ID).unwrap().ready);
        assert_eq!(actor.workers[ID].startup_timeout, GRACE);
        assert_eq!(actor.workers[ID].capped_starts, 0);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Running);
    }

    #[test]
    fn a_worker_that_never_finishes_starting_is_shown_as_not_responding_until_restarted() {
        // The fixture worker stays alive and never greets the host. Its
        // start-up time grows from 5 s to the 80 s cap in four attempts, and
        // three attempts at the cap then mark it as not responding.
        let (_scratch, mut actor) = actor();
        run_out_of_startup_time(&mut actor, 7);
        let plugin = &actor.registry.plugins[ID];
        assert!(plugin.enabled);
        assert_eq!(plugin.status, PluginStatus::Error);
        assert_eq!(
            plugin.message.as_deref(),
            Some("Not responding: did not start within 80s, 3 times")
        );
        let worker = &actor.workers[ID];
        assert!(worker.active.is_none() && worker.crashes.is_empty());
        assert_eq!(worker.logs.back(), plugin.message.as_ref());

        // It is not started again on its own, and calls fail straight away.
        actor.tick(Instant::now() + Duration::from_secs(3600));
        assert!(actor.workers[ID].active.is_none());
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Error);
        let (reply, replies) = mpsc::channel();
        actor.queue(ID, user_call(reply));
        assert!(matches!(
            replies.try_recv(),
            Ok(Err(Failure::Unavailable(reason))) if reason.starts_with("Not responding")
        ));
        assert!(actor.workers[ID].waiting.is_empty());

        // Restarting it starts it again, with the full grown start-up time.
        actor.admin(Admin::Restart(ID.into())).unwrap();
        actor.tick(actor.workers[ID].next_start);
        assert!(actor.active(ID).is_some());
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
        assert_eq!(actor.workers[ID].startup_timeout, Duration::from_secs(80));

        // It gets three more attempts at the cap before it stops again, and
        // disabling and enabling it is another way to retry.
        run_out_of_startup_time(&mut actor, 2);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
        run_out_of_startup_time(&mut actor, 1);
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Error);
        actor.admin(Admin::Enable(ID.into(), false, false)).unwrap();
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Disabled);
        actor.admin(Admin::Enable(ID.into(), true, false)).unwrap();
        actor.tick(Instant::now() + Duration::from_secs(3600));
        assert!(actor.active(ID).is_some());
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
    }

    /// Sends a call that the fixture worker never answers, lets it time out
    /// and its cancellation go unanswered, asserts that the worker was
    /// stopped without counting a crash or disabling the plugin, and returns
    /// the supervisor's reply to the call.
    fn time_out_a_call_that_ignores_cancellation(
        actor: &mut Actor,
        packets: &Receiver<Packet>,
        id: u64,
    ) -> CallResult {
        let (reply, replies) = mpsc::channel();
        actor.queue(
            ID,
            Call {
                id,
                ..user_call(reply)
            },
        );
        let slow = request(packets.try_recv().expect("the slow call"));
        assert_eq!(slow.method, "test.queued");
        let slow = slow.id.as_u64().unwrap();
        let deadline = actor.active(ID).unwrap().in_flight[&slow].deadline;
        actor.tick(deadline);
        let RpcMessage::Notification(cancel) = packets.try_recv().unwrap().message else {
            panic!("expected a cancel notice")
        };
        assert_eq!(cancel.method, CANCEL_REQUEST);
        assert_eq!(cancel.params, json!({"request_id": slow}));
        actor.tick(deadline + GRACE);
        let worker = &actor.workers[ID];
        assert!(worker.active.is_none(), "the hung worker was not stopped");
        assert!(worker.crashes.is_empty(), "a crash was counted");
        assert!(
            actor.registry.plugins[ID].enabled,
            "the plugin was disabled"
        );
        replies.try_recv().expect("a reply to the slow call")
    }

    fn assert_restarting_after_unanswered_cancellation(actor: &Actor) {
        let plugin = &actor.registry.plugins[ID];
        assert_eq!(plugin.status, PluginStatus::Starting);
        assert_eq!(
            plugin.message.as_deref(),
            Some("Plugin did not respond to cancellation; restarting")
        );
    }

    /// Sends a call and answers it.
    fn answer_a_call(actor: &mut Actor, packets: &Receiver<Packet>) {
        let (reply, replies) = mpsc::channel();
        actor.queue(ID, user_call(reply));
        let call = request(packets.try_recv().expect("the call"));
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::ok(call.id, json!({}))),
            None,
        );
        assert!(matches!(replies.try_recv(), Ok(Ok(_))));
    }

    #[test]
    fn a_live_worker_that_ignores_cancellation_is_restarted_without_counting_crashes() {
        // The fixture worker stays alive and answers one call per start, but
        // not the next one, not even its cancellation.
        let (_scratch, mut actor) = actor();
        // More restarts than the five crashes that would disable the plugin,
        // and than the hung restarts in a row that would stop it.
        for cycle in 1..=6 {
            let packets = writer(&mut actor, 64);
            ready(&mut actor);
            let generation = actor.registry.plugins[ID].worker_gen;
            answer_a_call(&mut actor, &packets);
            let result = time_out_a_call_that_ignores_cancellation(&mut actor, &packets, cycle);
            assert_restarting_after_unanswered_cancellation(&actor);
            // The caller learns that its call timed out.
            assert!(matches!(result, Err(Failure::TimedOut)), "{result:?}");
            let restart = actor.workers[ID].next_start;
            actor.tick(restart);
            assert!(
                actor.active(ID).is_some(),
                "the worker was not started again"
            );
            assert!(actor.registry.plugins[ID].worker_gen > generation);
        }
    }

    #[test]
    fn a_restart_for_an_unanswered_cancellation_does_not_blame_another_call() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        // A batch in flight that did nothing wrong.
        let (reply, replies) = mpsc::channel();
        actor.queue(
            ID,
            Call {
                id: 1,
                method: ENRICH_BATCH.into(),
                timeout: Duration::from_secs(60),
                ..user_call(reply)
            },
        );
        assert_eq!(request(packets.try_recv().unwrap()).method, ENRICH_BATCH);
        let result = time_out_a_call_that_ignores_cancellation(&mut actor, &packets, 2);
        assert_restarting_after_unanswered_cancellation(&actor);
        assert!(matches!(result, Err(Failure::TimedOut)), "{result:?}");
        let result = replies.try_recv().expect("a reply to the batch");
        assert!(matches!(result, Err(Failure::Unavailable(_))), "{result:?}");
    }

    #[test]
    fn a_worker_that_keeps_ignoring_cancellation_is_shown_as_not_responding_until_restarted() {
        // The fixture worker stays alive and never answers, not even a
        // cancellation.
        let (_scratch, mut actor) = actor();
        for cycle in 1..MAX_HUNG_RESTARTS {
            let packets = writer(&mut actor, 64);
            ready(&mut actor);
            let result =
                time_out_a_call_that_ignores_cancellation(&mut actor, &packets, cycle.into());
            assert!(matches!(result, Err(Failure::TimedOut)), "{result:?}");
            assert_restarting_after_unanswered_cancellation(&actor);
            actor.tick(actor.workers[ID].next_start);
            assert!(actor.active(ID).is_some());
        }
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        let result = time_out_a_call_that_ignores_cancellation(&mut actor, &packets, 9);
        assert!(matches!(result, Err(Failure::TimedOut)), "{result:?}");
        let plugin = &actor.registry.plugins[ID];
        assert_eq!(plugin.status, PluginStatus::Error);
        assert_eq!(
            plugin.message.as_deref(),
            Some("Not responding: did not answer a cancellation, 3 times")
        );
        assert_eq!(actor.workers[ID].logs.back(), plugin.message.as_ref());

        // It is not started again on its own, and calls fail straight away.
        actor.tick(Instant::now() + Duration::from_secs(3600));
        assert!(actor.active(ID).is_none());
        let (reply, replies) = mpsc::channel();
        actor.queue(ID, user_call(reply));
        assert!(matches!(
            replies.try_recv(),
            Ok(Err(Failure::Unavailable(reason))) if reason.starts_with("Not responding")
        ));

        // Restarting it by hand starts it again, with no crash counted.
        actor.admin(Admin::Restart(ID.into())).unwrap();
        actor.tick(actor.workers[ID].next_start);
        assert!(actor.active(ID).is_some());
        assert!(actor.workers[ID].crashes.is_empty());
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
        // The next hang restarts it again rather than stopping it.
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        time_out_a_call_that_ignores_cancellation(&mut actor, &packets, 10).unwrap_err();
        assert_restarting_after_unanswered_cancellation(&actor);
    }
}
