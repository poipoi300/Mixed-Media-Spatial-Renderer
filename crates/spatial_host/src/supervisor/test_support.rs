//! Owns shared Unix test fixtures for driving supervisor actor unit tests.

use std::fs;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::Value;
use spatial_api::PluginStatus;
use spatial_plugin_protocol::{RpcMessage, RpcRequest};

use crate::registry::Registry;
use crate::transport::Packet;

use super::actor::{Actor, Call, Reply};
use super::client::{CallResult, SupervisorOptions};

pub(super) const ID: &str = "builtin:fixture";

pub(super) fn actor() -> (tempfile::TempDir, Actor) {
    let scratch = tempfile::tempdir().unwrap();
    let plugin = scratch.path().join("fixture");
    let state = scratch.path().join("state");
    fs::create_dir(&plugin).unwrap();
    fs::write(
        plugin.join("spatial-plugin.toml"),
        r#"
        id = "fixture"
        version = "1.0.0"
        runtime = "rust"
        entry = "worker"
        host_api = "^1"
    "#,
    )
    .unwrap();
    let worker = plugin.join("worker");
    spatial_test_support::write_script(&worker, "#!/bin/sh\nexec sleep 30\n");
    let registry = Registry::load(&state, Some(&plugin), &[]).unwrap();
    let (tx, _rx) = mpsc::sync_channel(8);
    let mut actor = Actor::new(registry, tx, SupervisorOptions::default());
    actor.start(ID);
    (scratch, actor)
}

pub(super) fn writer(actor: &mut Actor, capacity: usize) -> Receiver<Packet> {
    let (tx, rx) = mpsc::sync_channel(capacity);
    actor.active(ID).unwrap().writer = Some(tx);
    rx
}

pub(super) fn request(packet: Packet) -> RpcRequest {
    let RpcMessage::Request(request) = packet.message else {
        panic!("expected a request")
    };
    request
}

pub(super) fn user_call(reply: mpsc::Sender<CallResult>) -> Call {
    Call {
        id: 1,
        method: "test.queued".into(),
        params: Value::Null,
        attachments: Vec::new(),
        grants: Vec::new(),
        timeout: Duration::from_secs(1),
        reply: Reply::User(reply, None),
        abandoned: Default::default(),
    }
}

/// Starts the fixture worker if it is stopped, then lets its start-up
/// time run out, `attempts` times.
pub(super) fn run_out_of_startup_time(actor: &mut Actor, attempts: usize) {
    for _ in 0..attempts {
        if actor.active(ID).is_none() {
            actor.tick(actor.workers[ID].next_start);
        }
        let deadline = actor.active(ID).expect("a started worker").deadline;
        actor.tick(deadline);
    }
}

pub(super) fn ready(actor: &mut Actor) {
    actor.active(ID).unwrap().ready = true;
    actor.registry.plugins.get_mut(ID).unwrap().status = PluginStatus::Running;
}

pub(super) fn assert_still_running(actor: &Actor, generation: u64) {
    let worker = &actor.workers[ID];
    assert!(worker.active.is_some(), "the worker was stopped");
    assert!(worker.crashes.is_empty(), "a crash was counted");
    let plugin = &actor.registry.plugins[ID];
    assert!(plugin.enabled);
    assert_eq!(plugin.status, PluginStatus::Running);
    assert_eq!(plugin.worker_gen, generation, "the worker was restarted");
}
