//! Owns periodic plugin health-check cadence, missed-check tracking,
//! and late-response recovery.

use std::time::{Duration, SystemTime};

use crate::registry::MissedHealth;

use super::actor::Actor;

pub(super) const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
/// A live worker that misses this many health checks in a row is shown as not
/// responding until it answers one.
pub(super) const MAX_MISSED_CHECKS: u32 = 3;

impl Actor {
    /// Counts a health check that the live worker did not answer in time, or
    /// that could not be sent because the worker stopped reading. After
    /// `MAX_MISSED_CHECKS` in a row the plugin shows as not responding, with
    /// the time of the latest miss, until the worker answers one. It keeps
    /// running, calls are still routed to it, and no crash is counted: the
    /// user can restart it.
    pub(super) fn missed_health_check(&mut self, id: &str, request: Option<u64>) {
        let Some(active) = self.active(id) else {
            return;
        };
        active.missed_checks += 1;
        if let Some(request) = request {
            if active.missed_requests.len() >= MAX_MISSED_CHECKS as usize {
                active.missed_requests.pop_front();
            }
            active.missed_requests.push_back(request);
        }
        let checks = active.missed_checks;
        if checks < MAX_MISSED_CHECKS {
            return;
        }
        let missed = MissedHealth {
            checks,
            last: SystemTime::now(),
        };
        self.registry
            .plugins
            .get_mut(id)
            .expect("known plugin")
            .missed_health = Some(missed);
        self.bump_plugins_rev();
        self.log(id, missed.to_string());
    }

    /// The live worker answered a health check, in time or late.
    pub(super) fn health_answered(&mut self, id: &str) {
        let Some(active) = self.active(id) else {
            return;
        };
        active.missed_checks = 0;
        active.missed_requests.clear();
        let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
        if plugin.missed_health.take().is_some() {
            self.bump_plugins_rev();
            self.log(id, "Plugin is responding again".into());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc::{self, Receiver};

    use serde_json::{json, Value};
    use spatial_api::PluginStatus;
    use spatial_plugin_protocol::content::methods::{
        CANCEL_REQUEST, PLUGIN_CONFIGURE, PLUGIN_HEALTH,
    };
    use spatial_plugin_protocol::{RpcError, RpcId, RpcMessage, RpcNotification, RpcResponse};

    use super::super::actor::{Actor, Admin};
    use super::super::test_support::{
        actor, assert_still_running, ready, request, user_call, writer, ID,
    };
    use super::super::GRACE;
    use super::*;
    use crate::transport::Packet;

    #[test]
    fn a_live_worker_that_misses_health_checks_keeps_running_without_counting_crashes() {
        // The fixture worker stays alive and never answers.
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        let generation = actor.registry.plugins[ID].worker_gen;
        // More misses than the five crashes that would disable the plugin.
        for _ in 0..6 {
            let check = actor.active(ID).unwrap().next_check;
            actor.tick(check);
            let health = request(packets.try_recv().expect("a health check"));
            assert_eq!(health.method, PLUGIN_HEALTH);
            let health = health.id.as_u64().unwrap();
            let deadline = actor.active(ID).unwrap().in_flight[&health].deadline;
            // The deadline is stamped from the real clock, behind `check`.
            let missed = deadline.max(check);
            actor.tick(missed);
            let RpcMessage::Notification(cancel) = packets.try_recv().unwrap().message else {
                panic!("expected a cancel notice")
            };
            assert_eq!(cancel.method, CANCEL_REQUEST);
            assert_eq!(cancel.params, json!({"request_id": health}));
            // Waiting out the cancellation does not turn the miss into a crash.
            actor.tick(missed + GRACE);
            assert_still_running(&actor, generation);
            assert!(!actor.active(ID).unwrap().in_flight.contains_key(&health));
            assert!(packets.try_recv().is_err());
            // A late answer is ignored.
            actor.rpc(
                ID,
                RpcMessage::Response(RpcResponse::ok(
                    RpcId::Number(health),
                    json!({"ok": false, "message": "late"}),
                )),
                None,
            );
            assert_still_running(&actor, generation);
        }
        let logs = &actor.workers[ID].logs;
        assert_eq!(
            logs.iter()
                .filter(|line| line.contains("did not answer a health check"))
                .count(),
            6,
            "{logs:?}"
        );
    }

    #[test]
    fn a_health_check_on_a_full_send_queue_is_skipped_without_counting_a_crash() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 1);
        ready(&mut actor);
        let generation = actor.registry.plugins[ID].worker_gen;
        actor
            .packet(
                ID,
                RpcMessage::Notification(RpcNotification::new("test.busy", Value::Null)),
                0,
                Vec::new(),
            )
            .unwrap();
        let check = actor.active(ID).unwrap().next_check;
        actor.tick(check);
        assert_still_running(&actor, generation);
        assert!(actor.active(ID).unwrap().in_flight.is_empty());

        // Once the worker drains its queue, the next check goes out.
        packets.try_recv().unwrap();
        let check = actor.active(ID).unwrap().next_check;
        actor.tick(check);
        assert_eq!(request(packets.try_recv().unwrap()).method, PLUGIN_HEALTH);
        assert_still_running(&actor, generation);
    }

    /// Sends the next health check and lets it go unanswered. Returns its
    /// request id.
    fn miss_health_check(actor: &mut Actor, packets: &Receiver<Packet>) -> u64 {
        let check = actor.active(ID).unwrap().next_check;
        actor.tick(check);
        let health = request(packets.try_recv().expect("a health check"));
        assert_eq!(health.method, PLUGIN_HEALTH);
        let health = health.id.as_u64().unwrap();
        let deadline = actor.active(ID).unwrap().in_flight[&health].deadline;
        // The deadline is stamped from the real clock, behind `check`.
        actor.tick(deadline.max(check));
        let RpcMessage::Notification(cancel) = packets.try_recv().unwrap().message else {
            panic!("expected a cancel notice")
        };
        assert_eq!(cancel.method, CANCEL_REQUEST);
        health
    }

    fn answer_health(actor: &mut Actor, request: u64, result: Value) {
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::ok(RpcId::Number(request), result)),
            None,
        );
    }

    fn not_responding(actor: &Actor) -> bool {
        let summary = actor
            .registry
            .list()
            .plugins
            .into_iter()
            .find(|plugin| plugin.id == ID)
            .unwrap();
        let plugin = &actor.registry.plugins[ID];
        assert_eq!(summary.not_responding, plugin.missed_health.is_some());
        assert_eq!(summary.status_message, plugin.status_message());
        summary.not_responding
    }

    fn assert_not_responding(actor: &Actor, misses: u32) {
        assert!(
            not_responding(actor),
            "the plugin is not shown as not responding"
        );
        let message = actor.registry.plugins[ID]
            .status_message()
            .unwrap_or_default();
        let message = message.as_str();
        let expected = format!("Not responding: missed {misses} health checks in a row, last at ");
        assert!(
            message.starts_with(&expected) && message.ends_with(" UTC"),
            "{message}"
        );
        assert_eq!(
            actor.workers[ID].logs.back().map(String::as_str),
            Some(message)
        );
    }

    #[test]
    fn a_live_worker_that_never_answers_health_checks_shows_as_not_responding_until_restarted() {
        // The fixture worker stays alive and never answers.
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        let generation = actor.registry.plugins[ID].worker_gen;
        for _ in 1..MAX_MISSED_CHECKS {
            miss_health_check(&mut actor, &packets);
        }
        assert!(!not_responding(&actor));
        assert_eq!(actor.registry.plugins[ID].message, None);

        miss_health_check(&mut actor, &packets);
        assert_still_running(&actor, generation);
        assert_not_responding(&actor, 3);
        // Each further miss updates the message.
        miss_health_check(&mut actor, &packets);
        assert_still_running(&actor, generation);
        assert_not_responding(&actor, 4);

        // Calls are still routed to it.
        let (reply, _replies) = mpsc::channel();
        actor.queue(ID, user_call(reply));
        assert_eq!(request(packets.try_recv().unwrap()).method, "test.queued");

        // Restarting it by hand starts a new worker without counting a crash.
        actor.admin(Admin::Restart(ID.into())).unwrap();
        assert!(!not_responding(&actor));
        assert_eq!(actor.registry.plugins[ID].status, PluginStatus::Starting);
        actor.tick(actor.workers[ID].next_start);
        assert!(actor.active(ID).is_some());
        assert!(actor.workers[ID].crashes.is_empty());
        assert_eq!(actor.registry.plugins[ID].worker_gen, generation + 1);
        assert!(!not_responding(&actor));
    }

    #[test]
    fn a_slow_worker_that_answers_a_missed_health_check_late_is_responding_again() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        let generation = actor.registry.plugins[ID].worker_gen;

        // Misses broken by an answer in time never add up.
        for _ in 0..3 {
            for _ in 1..MAX_MISSED_CHECKS {
                miss_health_check(&mut actor, &packets);
            }
            let check = actor.active(ID).unwrap().next_check;
            actor.tick(check);
            let health = request(packets.try_recv().unwrap()).id.as_u64().unwrap();
            answer_health(&mut actor, health, json!({"ok": true}));
            assert!(!not_responding(&actor));
        }

        let missed: Vec<u64> = (0..MAX_MISSED_CHECKS)
            .map(|_| miss_health_check(&mut actor, &packets))
            .collect();
        assert_not_responding(&actor, 3);

        // Confirming the cancellation of a missed check is not an answer.
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::err(
                RpcId::Number(missed[2]),
                RpcError {
                    code: RpcError::CANCELLED,
                    message: "cancelled".into(),
                    data: None,
                },
            )),
            None,
        );
        assert_not_responding(&actor, 3);

        // A late answer to a missed check shows the worker is responding
        // again. What it reports is stale, so the next check sets the status.
        answer_health(
            &mut actor,
            missed[1],
            json!({"ok": false, "message": "late"}),
        );
        assert!(!not_responding(&actor));
        assert_still_running(&actor, generation);
        assert_eq!(actor.registry.plugins[ID].message, None);
        assert_eq!(
            actor.workers[ID].logs.back().map(String::as_str),
            Some("Plugin is responding again")
        );
        // It takes another full run of misses to show it again.
        for _ in 1..MAX_MISSED_CHECKS {
            miss_health_check(&mut actor, &packets);
        }
        assert!(!not_responding(&actor));
        miss_health_check(&mut actor, &packets);
        assert_not_responding(&actor, 3);

        // An answer in time clears it and applies what the worker reports.
        let check = actor.active(ID).unwrap().next_check;
        actor.tick(check);
        let health = request(packets.try_recv().unwrap()).id.as_u64().unwrap();
        answer_health(&mut actor, health, json!({"ok": true, "message": "Ready"}));
        assert!(!not_responding(&actor));
        assert_still_running(&actor, generation);
        assert_eq!(actor.registry.plugins[ID].message.as_deref(), Some("Ready"));
    }

    #[test]
    fn health_checks_skipped_on_a_full_send_queue_count_as_missed() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 1);
        ready(&mut actor);
        let generation = actor.registry.plugins[ID].worker_gen;
        actor
            .packet(
                ID,
                RpcMessage::Notification(RpcNotification::new("test.busy", Value::Null)),
                0,
                Vec::new(),
            )
            .unwrap();
        for _ in 0..MAX_MISSED_CHECKS {
            let check = actor.active(ID).unwrap().next_check;
            actor.tick(check);
        }
        assert_still_running(&actor, generation);
        assert_not_responding(&actor, 3);

        // Once the worker drains its queue and answers, it is responding.
        packets.try_recv().unwrap();
        let check = actor.active(ID).unwrap().next_check;
        actor.tick(check);
        let health = request(packets.try_recv().unwrap()).id.as_u64().unwrap();
        answer_health(&mut actor, health, json!({"ok": true}));
        assert!(!not_responding(&actor));
        assert_still_running(&actor, generation);
    }

    #[test]
    fn changing_settings_of_a_worker_that_is_not_responding_clears_the_missed_checks() {
        let (_scratch, mut actor) = actor();
        let packets = writer(&mut actor, 64);
        ready(&mut actor);
        actor.registry.plugins.get_mut(ID).unwrap().message = Some("Ready".into());
        for _ in 0..MAX_MISSED_CHECKS {
            miss_health_check(&mut actor, &packets);
        }
        assert_not_responding(&actor, 3);
        actor.configure(ID);
        assert!(!not_responding(&actor));
        let plugin = &actor.registry.plugins[ID];
        assert_eq!(plugin.status, PluginStatus::Starting);
        assert_eq!(plugin.status_message().as_deref(), Some("Ready"));
        // Once the worker confirms the settings, it takes a full run of misses
        // to show it again.
        let configure = request(packets.try_recv().unwrap());
        assert_eq!(configure.method, PLUGIN_CONFIGURE);
        actor.rpc(
            ID,
            RpcMessage::Response(RpcResponse::ok(configure.id, Value::Null)),
            None,
        );
        assert!(actor.active(ID).unwrap().ready);
        for _ in 1..MAX_MISSED_CHECKS {
            miss_health_check(&mut actor, &packets);
        }
        assert!(!not_responding(&actor));
    }
}
