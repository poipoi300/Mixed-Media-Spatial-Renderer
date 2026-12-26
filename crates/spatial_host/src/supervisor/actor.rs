//! Owns the supervisor actor state, main event loop, command dispatch,
//! viewer-module validation, and per-worker log ring buffer.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;
use spatial_api::{ControlValues, PluginPreviewRequest, PluginStatus};
use spatial_plugin_protocol::{
    HttpMethod, PluginActivityNotice, PluginsLockfile, RpcId, RpcMessage, RpcNotification,
    RpcResponse,
};

use crate::catalog::Attachments;
use crate::registry::{Plugin, PluginChange, Registry};
use crate::resources::HOST_SCHEDULER_ACTIVITY_ID;
use crate::scheduler::Scheduler;
use crate::session::CatalogReader;
use crate::transport::{Event as TransportEvent, Packet, Process};
use crate::viewer_modules::ViewerModuleCache;
use crate::wake::Wake;

use super::client::{
    ActionListener, CallResult, CommitLock, Event, PublishOutcome, SupervisorOptions,
};
use super::grants::ReadGrant;
use super::lifecycle::{MAX_CAPPED_STARTS, MAX_HUNG_RESTARTS};
use super::streams::{SourceListener, YieldWait};

const MAX_LOG_LINES: usize = 500;

pub(super) enum Admin {
    List,
    Preview(PluginPreviewRequest, Option<PluginsLockfile>),
    Reconcile(PluginsLockfile, bool, BTreeSet<String>),
    Enable(String, bool, bool),
    Restart(String),
    Config(String, ControlValues),
    Logs(String),
    Apply(PluginChange),
}

pub(super) enum Command {
    Stop,
    Discovery(mpsc::Sender<crate::discovery::Providers>),
    Plugins(mpsc::Sender<Vec<Plugin>>),
    PluginsWithRev(mpsc::Sender<(u64, Vec<Plugin>)>),
    HttpRoute(HttpMethod, String, mpsc::Sender<Option<String>>),
    AttachCatalog(CatalogReader),
    AttachScheduler(Scheduler),
    AttachViewerCache(Arc<ViewerModuleCache>),
    DrainBroker,
    Bundled(mpsc::Sender<Vec<Plugin>>),
    Subscribe(u64, SyncSender<Event>, Wake),
    Unsubscribe(u64),
    Admin(Admin, mpsc::Sender<Result<Value>>),
    PublishChange(
        PluginChange,
        CommitLock,
        mpsc::Sender<Result<PublishOutcome>>,
    ),
    Call(String, Call),
    Notify(String, String, Value),
    HostRpcReady(String, u64, RpcResponse),
    ViewerPresence(u64, bool),
    YieldAck(u64, String, u64, u64),
    Cancel(String, u64),
    ListenSource(String, u64, u64),
    UnlistenSource(u64),
    ListenAction(String, ActionListener),
    UnlistenAction(String),
    ViewControls(String, Vec<String>),
    Credit(String, u64),
    Io(String, u64, TransportEvent),
    ReadReady(String, u64, u64, RpcId, String, Result<Vec<u8>>),
    CatalogReady(String, u64, RpcResponse),
}

pub(super) struct Call {
    pub(super) id: u64,
    pub(super) method: String,
    pub(super) params: Value,
    pub(super) attachments: Attachments,
    pub(super) grants: Vec<ReadGrant>,
    pub(super) timeout: Duration,
    pub(super) reply: Reply,
    pub(super) abandoned: Arc<std::sync::atomic::AtomicBool>,
}

pub(super) enum Reply {
    User(mpsc::Sender<CallResult>, Option<Wake>),
    Hello,
    Configure,
    ConfigPanel { config_rev: u64 },
    Health,
    ResourceReclaim { worker_gen: u64, gpu_index: u16 },
    ResourcePause { worker_gen: u64, seq: u64 },
}

pub(super) struct InFlight {
    pub(super) reply: Reply,
    pub(super) method: String,
    pub(super) grants: Vec<ReadGrant>,
    pub(super) deadline: Instant,
    pub(super) cancelled: bool,
    pub(super) abandoned: Arc<std::sync::atomic::AtomicBool>,
}

pub(super) struct Worker {
    pub(super) next_start: Instant,
    pub(super) crashes: VecDeque<Instant>,
    /// The time the next start may take: the configured timeout, grown after
    /// each start that ran out of it.
    pub(super) startup_timeout: Duration,
    /// Starts that ran out of the longest start-up time since the worker was
    /// last ready.
    pub(super) capped_starts: u32,
    /// Restarts because the worker did not answer a cancellation, since it last
    /// answered a call.
    pub(super) hung_restarts: u32,
    pub(super) active: Option<Active>,
    pub(super) waiting: VecDeque<Call>,
    pub(super) logs: VecDeque<String>,
}

impl Worker {
    /// The worker kept hanging and is stopped until the user retries it.
    pub(super) fn not_responding(&self) -> bool {
        self.capped_starts >= MAX_CAPPED_STARTS || self.hung_restarts >= MAX_HUNG_RESTARTS
    }

    pub(super) fn not_responding_reason(&self) -> String {
        if self.hung_restarts >= MAX_HUNG_RESTARTS {
            return format!(
                "Not responding: did not answer a cancellation, {} times",
                self.hung_restarts
            );
        }
        format!(
            "Not responding: did not start within {:?}, {} times",
            self.startup_timeout, self.capped_starts
        )
    }

    /// The user restarted, re-enabled or updated the plugin: give a worker
    /// that stopped responding another go.
    pub(super) fn retry(&mut self) {
        self.capped_starts = 0;
        self.hung_restarts = 0;
    }
}

pub(super) struct Active {
    pub(super) process: Process,
    pub(super) writer: Option<SyncSender<Packet>>,
    pub(super) outbound_packets: VecDeque<Packet>,
    pub(super) capabilities: BTreeSet<String>,
    pub(super) ready: bool,
    pub(super) configured_rev: Option<u64>,
    pub(super) in_flight_config_rev: Option<u64>,
    pub(super) deadline: Instant,
    pub(super) next_check: Instant,
    /// Health checks missed in a row since the worker last answered one.
    pub(super) missed_checks: u32,
    /// The latest missed health checks, so that a late answer to one counts.
    /// The last `MAX_MISSED_CHECKS` are enough: a late answer to an older one
    /// comes after those, or the worker is still busy with it.
    pub(super) missed_requests: VecDeque<u64>,
    pub(super) in_flight: BTreeMap<u64, InFlight>,
    pub(super) reads: usize,
    pub(super) catalog_reads: usize,
}

pub(super) struct Actor {
    pub(super) registry: Registry,
    pub(super) startup_timeout: Duration,
    pub(super) catalog: Option<CatalogReader>,
    pub(super) scheduler: Option<Scheduler>,
    pub(super) broker_wake: Option<Wake>,
    pub(super) viewer_cache: Option<Arc<ViewerModuleCache>>,
    pub(super) workers: BTreeMap<String, Worker>,
    pub(super) listeners: BTreeMap<u64, (SyncSender<Event>, Wake)>,
    pub(super) sources: BTreeMap<u64, SourceListener>,
    pub(super) action_listeners: BTreeMap<String, ActionListener>,
    pub(super) source_releases: BTreeSet<(String, u64, u64)>,
    pub(super) activities: BTreeMap<String, PluginActivityNotice>,
    pub(super) pending_activities: BTreeMap<(u64, String), PluginActivityNotice>,
    pub(super) viewers: BTreeSet<u64>,
    pub(super) yield_waits: BTreeMap<String, YieldWait>,
    pub(super) channel_publish_windows: BTreeMap<String, VecDeque<Instant>>,
    pub(super) channel_hop_windows: BTreeMap<(String, String), VecDeque<Instant>>,
    pub(super) tx: SyncSender<Command>,
    pub(super) next_id: u64,
    pub(super) plugins_rev: Arc<AtomicU64>,
}

impl Actor {
    pub(super) fn new(
        registry: Registry,
        tx: SyncSender<Command>,
        options: SupervisorOptions,
    ) -> Self {
        let mut actor = Self {
            startup_timeout: options.startup_timeout,
            workers: registry
                .plugins
                .keys()
                .map(|id| {
                    (
                        id.clone(),
                        Worker {
                            next_start: Instant::now(),
                            crashes: VecDeque::new(),
                            startup_timeout: options.startup_timeout,
                            capped_starts: 0,
                            hung_restarts: 0,
                            active: None,
                            waiting: VecDeque::new(),
                            logs: VecDeque::new(),
                        },
                    )
                })
                .collect(),
            registry,
            catalog: None,
            scheduler: None,
            broker_wake: None,
            viewer_cache: None,
            listeners: BTreeMap::new(),
            sources: BTreeMap::new(),
            action_listeners: BTreeMap::new(),
            source_releases: BTreeSet::new(),
            activities: BTreeMap::new(),
            pending_activities: BTreeMap::new(),
            viewers: BTreeSet::new(),
            yield_waits: BTreeMap::new(),
            channel_publish_windows: BTreeMap::new(),
            channel_hop_windows: BTreeMap::new(),
            tx,
            next_id: u64::MAX,
            plugins_rev: Arc::new(AtomicU64::new(1)),
        };
        actor.sync_all_viewer_modules();
        actor
    }

    pub(super) fn sync_all_viewer_modules(&mut self) {
        let ids: Vec<String> = self.registry.plugins.keys().cloned().collect();
        for id in ids {
            self.sync_viewer_modules_for(&id);
        }
    }

    pub(super) fn sync_viewer_modules_for(&mut self, id: &str) {
        let Some(plugin) = self.registry.plugins.get(id).cloned() else {
            self.registry.viewer_module_summaries.remove(id);
            return;
        };
        let has_worker = plugin.manifest.has_host_worker();
        if plugin.manifest.viewer_modules.is_empty() {
            self.registry.viewer_module_summaries.remove(id);
            if !has_worker {
                let entry = self.registry.plugins.get_mut(id).expect("known plugin");
                if !entry.enabled {
                    entry.status = PluginStatus::Disabled;
                    entry.message = None;
                } else {
                    entry.status = PluginStatus::Error;
                    entry.message =
                        Some("Plugin declares neither a host worker nor viewer modules".into());
                }
            }
            return;
        }
        if !plugin.enabled {
            self.registry.viewer_module_summaries.remove(id);
            if !has_worker {
                let entry = self.registry.plugins.get_mut(id).expect("known plugin");
                entry.status = PluginStatus::Disabled;
                entry.message = None;
            }
            return;
        }
        let report = crate::viewer_modules::validate_plugin_modules(&plugin);
        self.registry
            .viewer_module_summaries
            .insert(id.to_owned(), report.summaries);
        if !has_worker {
            let error = if !plugin.manifest.supports_current_platform() {
                Some("Plugin does not support this platform".to_owned())
            } else if let Some(dep_err) = self.registry.dependency_error(&plugin) {
                Some(dep_err)
            } else if !report.errors.is_empty() {
                Some(
                    report
                        .errors
                        .iter()
                        .map(|err| format!("{}: {}", err.module_id, err.message))
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            } else {
                None
            };
            let entry = self.registry.plugins.get_mut(id).expect("known plugin");
            if let Some(reason) = error {
                entry.status = PluginStatus::Error;
                entry.message = Some(reason);
            } else {
                entry.status = PluginStatus::Running;
                entry.message = None;
            }
        }
    }

    pub(super) fn run(&mut self, rx: &Receiver<Command>) {
        let mut next_tick = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next_tick {
                self.tick(now);
                next_tick = now + Duration::from_millis(25);
            }
            match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
                Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(command) => self.command(command),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub(super) fn bump_plugins_rev(&self) {
        self.plugins_rev.fetch_add(1, Ordering::Release);
        if let Some(cache) = &self.viewer_cache {
            cache.invalidate();
        }
        for (_, wake) in self.listeners.values() {
            wake.wake();
        }
    }

    pub(super) fn command(&mut self, command: Command) {
        match command {
            Command::Stop => unreachable!(),
            Command::Discovery(reply) => {
                let providers = self
                    .registry
                    .plugins
                    .iter()
                    .filter_map(|(id, p)| {
                        let active = self.workers.get(id)?.active.as_ref()?;
                        if !p.enabled
                            || !active.ready
                            || active.configured_rev != Some(p.config_rev)
                        {
                            return None;
                        }
                        Some((
                            id.clone(),
                            crate::discovery::Provider {
                                generation: (p.worker_gen, p.config_rev),
                                label: p.alias.to_string(),
                                data: p.data_dir.clone(),
                                crawler: active.capabilities.contains(
                                    spatial_plugin_protocol::PLUGIN_CAPABILITY_IMAGE_CRAWLER,
                                ),
                                semantic: active.capabilities.contains(
                                    spatial_plugin_protocol::PLUGIN_CAPABILITY_SEMANTIC_TARGET,
                                ),
                            },
                        ))
                    })
                    .collect();
                let _ = reply.send(providers);
            }
            Command::Plugins(reply) => {
                let _ = reply.send(self.registry.plugins.values().cloned().collect());
            }
            Command::PluginsWithRev(reply) => {
                let rev = self.plugins_rev.load(Ordering::Acquire);
                let _ = reply.send((rev, self.registry.plugins.values().cloned().collect()));
            }
            Command::HttpRoute(method, path, reply) => {
                let _ = reply.send(self.registry.http_route(method, &path));
            }
            Command::AttachCatalog(catalog) => self.catalog = Some(catalog),
            Command::AttachScheduler(scheduler) => {
                let tx = self.tx.clone();
                let wake = Wake::new(move || {
                    let _ = tx.try_send(Command::DrainBroker);
                });
                scheduler.register_broker_wake(wake.clone());
                self.scheduler = Some(scheduler);
                self.broker_wake = Some(wake);
                self.drain_broker_actions();
            }
            Command::AttachViewerCache(cache) => {
                cache.invalidate();
                self.viewer_cache = Some(cache);
            }
            Command::DrainBroker => {
                if let Some(wake) = &self.broker_wake {
                    wake.clear();
                }
                self.drain_broker_actions();
            }
            Command::Bundled(reply) => {
                let _ = reply.send(self.registry.bundled().cloned().collect());
            }
            Command::Subscribe(id, target, wake) => {
                self.listeners.insert(id, (target, wake));
                for (plugin_id, notice) in &self.activities {
                    self.pending_activities
                        .insert((id, plugin_id.clone()), notice.clone());
                }
                self.flush_activities();
            }
            Command::Unsubscribe(id) => {
                self.listeners.remove(&id);
                self.remove_viewer(id);
                self.pending_activities
                    .retain(|(session, _), _| *session != id);
                let ingests: Vec<_> = self
                    .sources
                    .iter()
                    .filter_map(|(&ingest, source)| (source.session == id).then_some(ingest))
                    .collect();
                for ingest in ingests {
                    self.release_source(ingest);
                }
                self.flush_activities();
            }
            Command::Admin(op, reply) => {
                let _ = reply.send(self.admin(op));
            }
            Command::PublishChange(change, commit, reply) => {
                let _ = reply.send(self.publish_change(change, commit));
            }
            Command::Call(id, call) => self.queue(&id, call),
            Command::Notify(id, method, params) => {
                if self.active(&id).is_some_and(|active| active.ready) {
                    let _ = self.enqueue_packet(
                        &id,
                        Packet {
                            message: RpcMessage::Notification(RpcNotification::new(method, params)),
                            msg_id: 0,
                            attachments: Vec::new(),
                        },
                    );
                }
            }
            Command::HostRpcReady(id, generation, response) => {
                if self
                    .registry
                    .plugins
                    .get(&id)
                    .is_some_and(|plugin| plugin.worker_gen == generation)
                {
                    let _ = self.enqueue_packet(
                        &id,
                        Packet {
                            message: RpcMessage::Response(response),
                            msg_id: 0,
                            attachments: Vec::new(),
                        },
                    );
                }
            }
            Command::ListenAction(job, listener) => {
                self.action_listeners.insert(job, listener);
            }
            Command::UnlistenAction(job) => {
                self.action_listeners.remove(&job);
            }
            Command::ViewerPresence(session, connected) => {
                if connected {
                    self.viewers.insert(session);
                } else {
                    self.remove_viewer(session);
                }
                self.flush_activities();
            }
            Command::YieldAck(session, id, generation, request) => {
                if id != HOST_SCHEDULER_ACTIVITY_ID
                    && self
                        .registry
                        .plugins
                        .get(&id)
                        .is_none_or(|plugin| plugin.worker_gen != generation)
                {
                    return;
                }
                if let Some(wait) = self.yield_waits.get_mut(&id) {
                    wait.acknowledge(session, request);
                    self.flush_activities();
                } else if id != HOST_SCHEDULER_ACTIVITY_ID
                    && self
                        .activities
                        .get(&id)
                        .is_some_and(|notice| notice.yield_request.is_none())
                {
                    let _ = self.send_yield_ack(&id, request);
                }
            }
            Command::Cancel(id, request) => self.cancel(&id, request, Instant::now()),
            Command::ListenSource(plugin_id, ingest, session) => {
                self.sources.insert(
                    ingest,
                    SourceListener {
                        plugin_id,
                        session,
                        last_seq: None,
                        generation: None,
                        credits: 0,
                        pending_credits: 0,
                        queued: VecDeque::new(),
                    },
                );
            }
            Command::UnlistenSource(ingest) => self.release_source(ingest),
            Command::ViewControls(layout, controls) => {
                self.registry.view_controls.insert(layout, controls);
            }
            Command::Credit(id, ingest) => {
                if let Some(source) = self
                    .sources
                    .get_mut(&ingest)
                    .filter(|source| source.plugin_id == id)
                {
                    source.pending_credits = source.pending_credits.saturating_add(1);
                    self.flush_credit(ingest);
                }
            }
            Command::Io(id, generation, event) => {
                if self
                    .registry
                    .plugins
                    .get(&id)
                    .is_some_and(|plugin| plugin.worker_gen == generation)
                {
                    self.io(&id, event);
                }
            }
            Command::CatalogReady(id, generation, response) => {
                if self
                    .registry
                    .plugins
                    .get(&id)
                    .is_some_and(|plugin| plugin.worker_gen == generation)
                {
                    if let Some(active) = self.active(&id) {
                        active.catalog_reads = active.catalog_reads.saturating_sub(1);
                        let _ = self.enqueue_packet(
                            &id,
                            Packet {
                                message: RpcMessage::Response(response),
                                msg_id: 0,
                                attachments: Vec::new(),
                            },
                        );
                    }
                }
            }
            Command::ReadReady(id, generation, call, request, mime, bytes) => {
                if self
                    .registry
                    .plugins
                    .get(&id)
                    .is_some_and(|plugin| plugin.worker_gen == generation)
                {
                    if let Some(active) = self.active(&id) {
                        active.reads = active.reads.saturating_sub(1);
                        let authorized = active.in_flight.get(&call).is_some_and(|entry| {
                            !entry.cancelled && !entry.abandoned.load(Ordering::Acquire)
                        });
                        self.read_response(&id, request, mime, bytes.ok().filter(|_| authorized));
                    }
                }
            }
        }
    }

    pub(super) fn active(&mut self, id: &str) -> Option<&mut Active> {
        self.workers.get_mut(id)?.active.as_mut()
    }

    pub(super) fn log(&mut self, id: &str, mut line: String) {
        if line.len() > 4096 {
            let end = (4093..=4096)
                .rev()
                .find(|&index| line.is_char_boundary(index))
                .expect("UTF-8 boundary");
            line.truncate(end);
        }
        if let Some(worker) = self.workers.get_mut(id) {
            if worker.logs.len() >= MAX_LOG_LINES {
                worker.logs.pop_front();
            }
            worker.logs.push_back(line);
        }
    }
}

pub(super) fn report(reply: Reply, result: CallResult) {
    if let Reply::User(reply, wake) = reply {
        let _ = reply.send(result);
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}
