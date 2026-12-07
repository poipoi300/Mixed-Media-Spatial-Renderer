//! Owns plugin lifecycles and routes framed RPC across process boundaries.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use spatial_api::{
    ControlValues, PluginLogsResponse, PluginPreviewRequest, PluginPreviewResponse, PluginStatus,
    PluginsListResponse,
};
use spatial_plugin_protocol::content::methods::*;
use spatial_plugin_protocol::{
    ActionCancelParams, ActionExecuteParams, ActionStateParams, CancelParams, ContentStamp,
    FrameKind, ItemKey, MemoryReservation, PluginActivityNotice, PluginConfigureParams,
    PluginHealthResult, PluginHelloParams, PluginHelloResult, PluginsLockfile, RpcError, RpcId,
    RpcMessage, RpcNotification, RpcRequest, RpcResponse, SourceIngestParams,
    SourceItemsBatchParams, PROTOCOL_VERSION,
};

use crate::action_jobs::ActionJobs;
use crate::catalog::{approved_path, Attachments};
use crate::registry::Registry;
use crate::transport::{self, Event as TransportEvent, Packet, Process};

pub use crate::registry::{Plugin, PluginChange};
pub use crate::transport::tcp_authenticate;

const GRACE: Duration = Duration::from_secs(5);
const RESTART_DELAY: Duration = Duration::from_millis(250);
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
const CRASH_WINDOW: Duration = Duration::from_secs(60);
const MAX_LOG_LINES: usize = 500;
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_QUEUED_CALLS: usize = 128;
const MAX_IN_FLIGHT: usize = 64;

#[derive(Debug, Clone)]
pub struct ReadGrant {
    pub item_id: u64,
    pub repr_index: usize,
    pub path: PathBuf,
    pub mime: String,
    pub stamp: Option<ContentStamp>,
    pub roots: Arc<Vec<PathBuf>>,
}

#[derive(Debug, Deserialize)]
struct ReadItemParams {
    item_id: u64,
    repr_index: usize,
    max_bytes: Option<usize>,
}

fn read_grant(grant: &ReadGrant, limit: Option<usize>) -> Result<Vec<u8>> {
    let path = approved_path(&grant.path, &grant.roots).context("access denied")?;
    let mut file = transport::open_approved(&path)?;
    let metadata = file.metadata()?;
    let limit = limit.unwrap_or(MAX_FILE_BYTES).min(MAX_FILE_BYTES);
    if !metadata.is_file() || metadata.len() > limit as u64 {
        bail!("access denied")
    }
    if let Some(expected @ ContentStamp::File { .. }) = &grant.stamp {
        if crate::core_builtin::stamp_from_metadata(&metadata)? != *expected {
            bail!("access denied")
        }
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit
        || crate::core_builtin::stamp_from_metadata(&file.metadata()?)?
            != crate::core_builtin::stamp_from_metadata(&metadata)?
    {
        bail!("access denied");
    }
    Ok(bytes)
}

#[derive(Debug, Clone)]
pub enum Event {
    Activity {
        plugin_id: String,
        notice: PluginActivityNotice,
    },
    Source {
        plugin_id: String,
        generation: u64,
        batch: SourceItemsBatchParams,
        reservation: Option<Arc<MemoryReservation>>,
    },
    Restarted {
        plugin_id: String,
        generation: u64,
    },
}

#[derive(Debug, Clone)]
pub enum Failure {
    Crashed { attributed: bool, reason: String },
    Unavailable(String),
    Rejected(String),
    MethodNotFound(String),
    Cancelled,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crashed { reason, .. }
            | Self::Unavailable(reason)
            | Self::Rejected(reason)
            | Self::MethodNotFound(reason) => f.write_str(reason),
            Self::Cancelled => f.write_str("Plugin request cancelled"),
        }
    }
}

impl std::error::Error for Failure {}

type CallResult = std::result::Result<Value, Failure>;

pub struct PendingCall {
    pub id: u64,
    plugin: String,
    rx: Receiver<CallResult>,
    tx: SyncSender<Command>,
    settled: bool,
    abandoned: Arc<std::sync::atomic::AtomicBool>,
}

impl PendingCall {
    pub fn try_result<T: DeserializeOwned>(&mut self) -> Option<std::result::Result<T, Failure>> {
        let result = match self.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                Err(Failure::Unavailable("Supervisor stopped".into()))
            }
        };
        self.settled = true;
        Some(result.and_then(decode))
    }

    pub fn wait<T: DeserializeOwned>(mut self, timeout: Duration) -> Result<T> {
        let result = self
            .rx
            .recv_timeout(timeout)
            .context("Plugin request timed out")?;
        self.settled = true;
        Ok(decode(result?)?)
    }
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        if !self.settled {
            self.abandoned.store(true, Ordering::Release);
            let _ = self
                .tx
                .try_send(Command::Cancel(self.plugin.clone(), self.id));
        }
    }
}

fn decode<T: DeserializeOwned>(value: Value) -> std::result::Result<T, Failure> {
    serde_json::from_value(value).map_err(|error| Failure::Rejected(error.to_string()))
}

#[derive(Clone)]
pub struct Supervisor {
    handle: Arc<Handle>,
}

struct Handle {
    tx: SyncSender<Command>,
    ids: AtomicU64,
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Stop);
    }
}

enum Admin {
    List,
    Preview(PluginPreviewRequest, Option<PluginsLockfile>),
    Reconcile(PluginsLockfile, bool, BTreeSet<String>),
    ActionRunning(String, String, Vec<ItemKey>),
    ActionOwner(String),
    Enable(String, bool, bool),
    Restart(String),
    Config(String, ControlValues),
    Logs(String),
    Apply(PluginChange),
}

enum Command {
    Stop,
    Plugins(mpsc::Sender<Vec<Plugin>>),
    Subscribe(u64, SyncSender<Event>),
    Unsubscribe(u64),
    Admin(Admin, mpsc::Sender<Result<Value>>),
    Call(String, Call),
    CallRunning(String, Call),
    Notify(String, RpcNotification),
    Cancel(String, u64),
    ListenSource(String, u64, u64),
    UnlistenSource(u64),
    ViewControls(String, Vec<String>),
    Credit(String, u64),
    Io(String, u64, TransportEvent),
    ReadReady(String, u64, u64, RpcId, String, Result<Vec<u8>>),
}

struct Call {
    id: u64,
    method: String,
    params: Value,
    attachments: Attachments,
    grants: Vec<ReadGrant>,
    timeout: Duration,
    reply: Reply,
    abandoned: Arc<std::sync::atomic::AtomicBool>,
}

enum Reply {
    User(mpsc::Sender<CallResult>),
    Hello,
    Configure,
    Health,
}

enum ActionCall {
    Execute(ActionExecuteParams),
    State(Vec<String>),
    Cancel(String),
}

struct InFlight {
    action: Option<ActionCall>,
    reply: Reply,
    method: String,
    grants: Vec<ReadGrant>,
    deadline: Instant,
    cancelled: bool,
    abandoned: Arc<std::sync::atomic::AtomicBool>,
}

struct Worker {
    next_start: Instant,
    crashes: VecDeque<Instant>,
    active: Option<Active>,
    waiting: VecDeque<Call>,
    logs: VecDeque<String>,
}

struct Active {
    process: Process,
    writer: Option<SyncSender<Packet>>,
    ready: bool,
    configured_rev: Option<u64>,
    in_flight_config_rev: Option<u64>,
    deadline: Instant,
    next_check: Instant,
    in_flight: BTreeMap<u64, InFlight>,
    reads: usize,
}

struct SourceListener {
    plugin_id: String,
    session: u64,
    last_seq: Option<u64>,
    credits: u32,
    pending_credits: u32,
    queued: VecDeque<Event>,
}

struct Actor {
    registry: Registry,
    jobs: ActionJobs,
    workers: BTreeMap<String, Worker>,
    listeners: BTreeMap<u64, SyncSender<Event>>,
    sources: BTreeMap<u64, SourceListener>,
    activities: BTreeMap<String, PluginActivityNotice>,
    tx: SyncSender<Command>,
    next_id: u64,
}

impl Supervisor {
    pub fn start(state_dir: &Path, bundled: Option<&Path>, paths: &[PathBuf]) -> Result<Self> {
        let registry = Registry::load(state_dir, bundled, paths)?;
        let (tx, rx) = mpsc::sync_channel(256);
        let mut actor = Actor::new(registry, tx.clone());
        thread::Builder::new()
            .name("spatial-plugin-supervisor".into())
            .spawn(move || actor.run(&rx))?;
        Ok(Self {
            handle: Arc::new(Handle {
                tx,
                ids: AtomicU64::new(1),
            }),
        })
    }

    pub fn id(&self) -> u64 {
        self.handle.ids.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, command: Command) -> Result<()> {
        self.handle
            .tx
            .send(command)
            .map_err(|_| anyhow!("Supervisor stopped"))
    }

    pub fn plugins(&self) -> Result<Vec<Plugin>> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Plugins(tx))?;
        rx.recv().context("Supervisor stopped")
    }

    fn admin<T: DeserializeOwned>(&self, op: Admin) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Admin(op, tx))?;
        Ok(serde_json::from_value(
            rx.recv().context("Supervisor stopped")??,
        )?)
    }

    pub fn list(&self) -> Result<PluginsListResponse> {
        self.admin(Admin::List)
    }
    pub fn preview(&self, request: PluginPreviewRequest) -> Result<PluginPreviewResponse> {
        self.admin(Admin::Preview(request, None))
    }
    pub(crate) fn preview_locked(
        &self,
        request: PluginPreviewRequest,
        lock: &PluginsLockfile,
    ) -> Result<PluginPreviewResponse> {
        self.admin(Admin::Preview(request, Some(lock.clone())))
    }

    pub(crate) fn reconcile(
        &self,
        lock: &PluginsLockfile,
        rollback_available: bool,
        rollback_ids: BTreeSet<String>,
    ) -> Result<()> {
        self.admin::<Value>(Admin::Reconcile(
            lock.clone(),
            rollback_available,
            rollback_ids,
        ))?;
        Ok(())
    }

    pub(crate) fn action_running(&self, id: &str, action: &str, items: &[ItemKey]) -> Result<bool> {
        self.admin(Admin::ActionRunning(
            id.into(),
            action.into(),
            items.to_vec(),
        ))
    }

    pub(crate) fn action_owner(&self, job: &str) -> Result<String> {
        self.admin(Admin::ActionOwner(job.into()))
    }

    pub fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        cascade: bool,
    ) -> Result<PluginsListResponse> {
        self.admin(Admin::Enable(id.into(), enabled, cascade))
    }
    pub fn restart(&self, id: &str) -> Result<PluginsListResponse> {
        self.admin(Admin::Restart(id.into()))
    }
    pub fn configure(&self, id: &str, values: ControlValues) -> Result<PluginsListResponse> {
        self.admin(Admin::Config(id.into(), values))
    }
    pub fn logs(&self, id: &str) -> Result<PluginLogsResponse> {
        self.admin(Admin::Logs(id.into()))
    }
    /// Adds, replaces and removes installed plugins in one step; replaced and
    /// removed versions are told to shut down and stopped.
    pub fn apply(&self, change: PluginChange) -> Result<PluginsListResponse> {
        self.admin(Admin::Apply(change))
    }

    pub fn subscribe(&self, session: u64) -> Result<Receiver<Event>> {
        let (tx, rx) = mpsc::sync_channel(64);
        self.send(Command::Subscribe(session, tx))?;
        Ok(rx)
    }

    pub fn unsubscribe(&self, session: u64) {
        let _ = self.send(Command::Unsubscribe(session));
    }

    pub fn listen_source(&self, id: &str, ingest: u64, session: u64) -> Result<()> {
        self.send(Command::ListenSource(id.into(), ingest, session))
    }

    pub fn unlisten_source(&self, ingest: u64) {
        let _ = self.send(Command::UnlistenSource(ingest));
    }

    pub fn view_controls(&self, layout: &str, controls: Vec<String>) {
        let _ = self.send(Command::ViewControls(layout.to_owned(), controls));
    }

    pub fn credit(&self, id: &str, ingest: u64) {
        let _ = self.send(Command::Credit(id.into(), ingest));
    }

    pub fn notify(&self, id: &str, method: &'static str, params: &impl Serialize) -> Result<()> {
        self.send(Command::Notify(
            id.into(),
            RpcNotification::new(method, serde_json::to_value(params)?),
        ))
    }

    pub fn call(
        &self,
        id: &str,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
    ) -> Result<PendingCall> {
        self.call_with(
            id,
            method,
            params,
            CallOptions {
                timeout,
                ..Default::default()
            },
        )
    }

    pub fn call_with(
        &self,
        plugin: &str,
        method: &str,
        params: &impl Serialize,
        options: CallOptions,
    ) -> Result<PendingCall> {
        self.call_mode(plugin, method, params, options, false)
    }

    pub(crate) fn call_running(
        &self,
        plugin: &str,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
    ) -> Result<PendingCall> {
        self.call_mode(
            plugin,
            method,
            params,
            CallOptions {
                timeout,
                ..Default::default()
            },
            true,
        )
    }

    fn call_mode(
        &self,
        plugin: &str,
        method: &str,
        params: &impl Serialize,
        options: CallOptions,
        require_ready: bool,
    ) -> Result<PendingCall> {
        let id = self.id();
        let (tx, rx) = mpsc::channel();
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let call = Call {
            id,
            method: method.into(),
            params: serde_json::to_value(params)?,
            attachments: options.attachments,
            grants: options.grants,
            timeout: options.timeout,
            reply: Reply::User(tx),
            abandoned: abandoned.clone(),
        };
        self.send(if require_ready {
            Command::CallRunning(plugin.into(), call)
        } else {
            Command::Call(plugin.into(), call)
        })?;
        Ok(PendingCall {
            id,
            plugin: plugin.into(),
            rx,
            tx: self.handle.tx.clone(),
            settled: false,
            abandoned,
        })
    }
}

pub struct CallOptions {
    pub timeout: Duration,
    pub attachments: Attachments,
    pub grants: Vec<ReadGrant>,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(25),
            attachments: Vec::new(),
            grants: Vec::new(),
        }
    }
}

impl Actor {
    fn new(registry: Registry, tx: SyncSender<Command>) -> Self {
        Self {
            workers: registry
                .plugins
                .keys()
                .map(|id| {
                    (
                        id.clone(),
                        Worker {
                            next_start: Instant::now(),
                            crashes: VecDeque::new(),
                            active: None,
                            waiting: VecDeque::new(),
                            logs: VecDeque::new(),
                        },
                    )
                })
                .collect(),
            registry,
            jobs: ActionJobs::default(),
            listeners: BTreeMap::new(),
            sources: BTreeMap::new(),
            activities: BTreeMap::new(),
            tx,
            next_id: u64::MAX,
        }
    }

    fn run(&mut self, rx: &Receiver<Command>) {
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

    fn command(&mut self, command: Command) {
        match command {
            Command::Stop => unreachable!(),
            Command::Plugins(reply) => {
                let _ = reply.send(self.registry.plugins.values().cloned().collect());
            }
            Command::Subscribe(id, target) => {
                for (plugin_id, notice) in &self.activities {
                    let _ = target.try_send(Event::Activity {
                        plugin_id: plugin_id.clone(),
                        notice: notice.clone(),
                    });
                }
                self.listeners.insert(id, target);
            }
            Command::Unsubscribe(id) => {
                self.listeners.remove(&id);
                self.sources.retain(|_, source| source.session != id);
            }
            Command::Admin(op, reply) => {
                let _ = reply.send(self.admin(op));
            }
            Command::Call(id, call) => self.queue(&id, call),
            Command::CallRunning(id, call) => {
                if !self.active(&id).is_some_and(|active| active.ready)
                    || self.registry.plugins[&id].status != PluginStatus::Running
                {
                    report(
                        call.reply,
                        Err(Failure::Unavailable(format!("Plugin {id} is unavailable"))),
                    );
                } else if self
                    .active(&id)
                    .is_some_and(|active| active.in_flight.len() >= MAX_IN_FLIGHT)
                {
                    report(
                        call.reply,
                        Err(Failure::Rejected("Plugin IPC is busy".into())),
                    );
                } else if let Some(call) = self.send_call(&id, call) {
                    report(
                        call.reply,
                        Err(Failure::Rejected("Plugin IPC is busy".into())),
                    );
                }
            }
            Command::Notify(id, note) => {
                let _ = self.packet(&id, RpcMessage::Notification(note), 0, Vec::new());
            }
            Command::Cancel(id, request) => self.cancel(&id, request, Instant::now()),
            Command::ListenSource(plugin_id, ingest, session) => {
                self.sources.insert(
                    ingest,
                    SourceListener {
                        plugin_id,
                        session,
                        last_seq: None,
                        credits: 0,
                        pending_credits: 0,
                        queued: VecDeque::new(),
                    },
                );
            }
            Command::UnlistenSource(ingest) => {
                self.sources.remove(&ingest);
            }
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

    fn admin(&mut self, op: Admin) -> Result<Value> {
        match op {
            Admin::List => {}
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
            Admin::ActionRunning(id, action, items) => {
                return Ok(json!(self.jobs.is_running(&id, &action, &items)));
            }
            Admin::ActionOwner(job) => return Ok(json!(self.jobs.owner(&job)?)),
            Admin::Enable(id, enabled, cascade) => {
                for affected in self.registry.enabled(&id, enabled, cascade)? {
                    if enabled {
                        self.workers
                            .get_mut(&affected)
                            .expect("known worker")
                            .crashes
                            .clear();
                    } else {
                        self.reset(&affected, "Plugin disabled", false);
                    }
                }
            }
            Admin::Restart(id) => {
                let plugin = self
                    .registry
                    .plugins
                    .get(&id)
                    .context("Unknown or non-removable plugin")?;
                if !plugin.enabled {
                    bail!("Enable the plugin before restarting it")
                }
                self.reset(&id, "Plugin restarted", false);
            }
            Admin::Config(id, values) => {
                self.registry.set_config(&id, values)?;
                if self.active(&id).is_some_and(|active| active.ready) {
                    self.configure(&id);
                }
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
        Ok(serde_json::to_value(self.registry.list())?)
    }

    fn apply(&mut self, change: PluginChange) -> Result<()> {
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
            }
        }
        self.registry.apply(&change)?;
        for id in &change.removes {
            self.workers.remove(id);
            self.activities.remove(id);
        }
        for plugin in &change.upserts {
            self.workers
                .entry(plugin.id.to_string())
                .or_insert_with(|| Worker {
                    next_start: Instant::now(),
                    crashes: VecDeque::new(),
                    active: None,
                    waiting: VecDeque::new(),
                    logs: VecDeque::new(),
                });
        }
        Ok(())
    }

    fn active(&mut self, id: &str) -> Option<&mut Active> {
        self.workers.get_mut(id)?.active.as_mut()
    }

    fn log(&mut self, id: &str, mut line: String) {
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

    fn tick(&mut self, now: Instant) {
        self.flush_sources();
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
            if !self.registry.plugins[&id].enabled {
                continue;
            }
            if self.active(&id).is_none() {
                if self.workers[&id].next_start <= now {
                    self.start(&id);
                }
                continue;
            }
            let active = self.active(&id).expect("active plugin");
            let exit = match active.process.exited() {
                Ok(Some(status)) => Some(format!("Plugin exited with {status}")),
                Err(error) => Some(error.to_string()),
                Ok(None) if !active.ready && now >= active.deadline => {
                    Some("Plugin handshake timed out".into())
                }
                Ok(None) => None,
            };
            if let Some(reason) = exit {
                self.reset(&id, &reason, true);
                continue;
            }
            let expired: Vec<_> = active
                .in_flight
                .iter()
                .filter(|(_, call)| {
                    now >= call.deadline
                        || (!call.cancelled && call.abandoned.load(Ordering::Acquire))
                })
                .map(|(&id, call)| (id, call.cancelled))
                .collect();
            if expired.iter().any(|(_, cancelled)| *cancelled) {
                self.reset(&id, "Plugin did not respond to cancellation", true);
                continue;
            }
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
    }

    fn start(&mut self, id: &str) {
        let plugin = &self.registry.plugins[id];
        if !plugin.manifest.supports_current_platform() {
            self.set_error(id, "Plugin does not support this platform");
            return;
        }
        if let Some(reason) = self.registry.dependency_error(plugin) {
            self.set_error(id, &reason);
            return;
        }
        let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
        plugin.worker_gen += 1;
        let generation = plugin.worker_gen;
        plugin.status = PluginStatus::Starting;
        plugin.message = None;
        let tx = self.tx.clone();
        let key = id.to_owned();
        let emit =
            Arc::new(move |event| tx.send(Command::Io(key.clone(), generation, event)).is_ok());
        match transport::spawn(plugin, emit) {
            Ok(process) => {
                let worker = self.workers.get_mut(id).expect("known worker");
                let now = Instant::now();
                worker.active = Some(Active {
                    process,
                    writer: None,
                    ready: false,
                    configured_rev: None,
                    in_flight_config_rev: None,
                    deadline: now + GRACE,
                    next_check: now + HEALTH_INTERVAL,
                    in_flight: BTreeMap::new(),
                    reads: 0,
                });
            }
            Err(error) => self.reset(id, &error.to_string(), true),
        }
    }

    fn set_error(&mut self, id: &str, reason: &str) {
        let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
        plugin.status = PluginStatus::Error;
        plugin.message = Some(reason.into());
        let worker = self.workers.get_mut(id).expect("known worker");
        worker.next_start = Instant::now() + Duration::from_secs(2);
        for call in worker.waiting.drain(..) {
            report(call.reply, Err(Failure::Unavailable(reason.into())));
        }
    }

    fn broadcast(&mut self, event: Event) {
        self.listeners.retain(|_, target| {
            !matches!(
                target.try_send(event.clone()),
                Err(mpsc::TrySendError::Disconnected(_))
            )
        });
    }

    fn reset(&mut self, id: &str, reason: &str, crashed: bool) {
        self.log(id, reason.to_owned());
        self.jobs.reset(id);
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
        self.broadcast(Event::Restarted {
            plugin_id: id.into(),
            generation,
        });
        self.activities.remove(id);
        self.broadcast(Event::Activity {
            plugin_id: id.into(),
            notice: PluginActivityNotice::default(),
        });
    }

    fn queue(&mut self, id: &str, call: Call) {
        let worker = self.workers.get_mut(id);
        let plugin = self.registry.plugins.get(id);
        match (worker, plugin) {
            (Some(worker), Some(plugin))
                if plugin.enabled && worker.waiting.len() < MAX_QUEUED_CALLS =>
            {
                worker.waiting.push_back(call);
                self.pump(id);
            }
            _ => report(
                call.reply,
                Err(Failure::Unavailable(format!("Plugin {id} is unavailable"))),
            ),
        }
    }

    fn pump(&mut self, id: &str) {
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

    fn internal(&mut self, id: &str, method: &str, params: Value, reply: Reply) {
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
                timeout: GRACE,
                reply,
                abandoned: Default::default(),
            },
        );
        debug_assert!(waiting.is_none());
    }

    fn send_call(&mut self, id: &str, mut call: Call) -> Option<Call> {
        if call.abandoned.load(Ordering::Acquire) {
            return None;
        }
        let action = match self.prepare_action(id, &mut call) {
            Ok(action) => action,
            Err(error) => {
                report(call.reply, Err(Failure::Rejected(error.to_string())));
                return None;
            }
        };
        let ingest = (call.method == SOURCE_INGEST)
            .then(|| serde_json::from_value::<SourceIngestParams>(call.params.clone()).ok())
            .flatten();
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
            Err(mpsc::TrySendError::Full(packet)) if matches!(call.reply, Reply::User(_)) => {
                let RpcMessage::Request(request) = packet.message else {
                    unreachable!()
                };
                call.params = request.params;
                call.attachments = packet.attachments;
                return Some(call);
            }
            Err(_) => {
                let internal = !matches!(call.reply, Reply::User(_));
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
            }
        }
        if let Some(active) = self.active(id) {
            active.in_flight.insert(
                call.id,
                InFlight {
                    action,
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

    fn prepare_action(&self, id: &str, call: &mut Call) -> Result<Option<ActionCall>> {
        match call.method.as_str() {
            ACTION_EXECUTE => {
                let mut params: ActionExecuteParams = serde_json::from_value(call.params.clone())?;
                self.jobs.prepare(id, &mut params)?;
                call.params = serde_json::to_value(&params)?;
                Ok(Some(ActionCall::Execute(params)))
            }
            ACTION_STATE => {
                let params: ActionStateParams = serde_json::from_value(call.params.clone())?;
                Ok(Some(ActionCall::State(
                    self.jobs.for_item(id, &params.item_key),
                )))
            }
            ACTION_CANCEL => {
                let params: ActionCancelParams = serde_json::from_value(call.params.clone())?;
                if !self.jobs.contains(id, &params.job_id) {
                    bail!("Unknown action job");
                }
                Ok(Some(ActionCall::Cancel(params.job_id)))
            }
            _ => Ok(None),
        }
    }

    fn writer(&mut self, id: &str) -> Option<&SyncSender<Packet>> {
        self.active(id)?.writer.as_ref()
    }

    fn packet(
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

    fn cancel(&mut self, id: &str, request: u64, now: Instant) {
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

    fn io(&mut self, id: &str, event: TransportEvent) {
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
                };
                self.internal(id, PLUGIN_HELLO, json!(params), Reply::Hello);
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

    fn configure(&mut self, id: &str) {
        let plugin = &self.registry.plugins[id];
        let params = PluginConfigureParams {
            settings: plugin.settings.clone(),
            config_rev: plugin.config_rev,
        };
        let active = self.active(id).expect("configuring worker");
        debug_assert!(active.in_flight_config_rev.is_none());
        active.in_flight_config_rev = Some(params.config_rev);
        active.ready = false;
        active.deadline = Instant::now() + GRACE;
        self.registry
            .plugins
            .get_mut(id)
            .expect("known plugin")
            .status = PluginStatus::Starting;
        self.internal(id, PLUGIN_CONFIGURE, json!(params), Reply::Configure);
    }

    fn rpc(&mut self, id: &str, message: RpcMessage, reservation: Option<Arc<MemoryReservation>>) {
        match message {
            RpcMessage::Response(response) if response.jsonrpc == "2.0" => {
                let Some(request) = response.id.as_u64() else {
                    return;
                };
                let Some(call) = self
                    .active(id)
                    .and_then(|active| active.in_flight.remove(&request))
                else {
                    return;
                };
                let result = if call.cancelled {
                    Err(Failure::Cancelled)
                } else if let Some(error) = response.error {
                    if error.code == RpcError::METHOD_NOT_FOUND {
                        Err(Failure::MethodNotFound(error.message))
                    } else {
                        Err(Failure::Rejected(error.message))
                    }
                } else {
                    Ok(response.result.unwrap_or(Value::Null))
                };
                match call.reply {
                    Reply::Hello => {
                        if result
                            .and_then(decode::<PluginHelloResult>)
                            .is_ok_and(|hello| hello.protocol_version == PROTOCOL_VERSION)
                        {
                            self.configure(id);
                        } else {
                            self.reset(id, "Plugin rejected protocol handshake", true);
                        }
                    }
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
                            active.ready = true;
                            let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
                            plugin.status = PluginStatus::Running;
                            plugin.message = None;
                        }
                    }
                    Reply::Health => match result.and_then(decode::<PluginHealthResult>) {
                        Ok(health) if self.active(id).is_some_and(|active| active.ready) => {
                            let plugin = self.registry.plugins.get_mut(id).expect("known plugin");
                            plugin.status = if health.ok {
                                PluginStatus::Running
                            } else {
                                PluginStatus::Error
                            };
                            plugin.message = health.message;
                        }
                        Ok(_) => {}
                        Err(error) => self.log(id, error.to_string()),
                    },
                    reply => {
                        let result = result.and_then(|value| {
                            match call.action {
                                Some(ActionCall::Execute(params)) => {
                                    return self
                                        .jobs
                                        .execution(id, params, value)
                                        .map_err(|error| Failure::Rejected(error.to_string()));
                                }
                                Some(ActionCall::State(observed)) => {
                                    self.jobs.state(id, &observed, &value)
                                }
                                Some(ActionCall::Cancel(job)) => self.jobs.remove(id, &job),
                                None => {}
                            }
                            Ok(value)
                        });
                        report(reply, result);
                    }
                }
                self.pump(id);
            }
            RpcMessage::Notification(note) if note.jsonrpc == "2.0" => {
                self.notification(id, note, reservation)
            }
            RpcMessage::Request(request)
                if request.jsonrpc == "2.0" && request.method == "host.read_item" =>
            {
                self.read_item(id, request);
            }
            RpcMessage::Request(request) if request.jsonrpc == "2.0" => {
                let response = RpcResponse::err(
                    request.id,
                    RpcError::new(RpcError::METHOD_NOT_FOUND, "Unknown host RPC"),
                );
                let _ = self.packet(id, RpcMessage::Response(response), 0, Vec::new());
            }
            _ => {}
        }
    }

    fn notification(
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
            PLUGIN_ACTIVITY => {
                if let Ok(notice) = serde_json::from_value::<PluginActivityNotice>(note.params) {
                    self.activities.insert(id.to_owned(), notice.clone());
                    self.broadcast(Event::Activity {
                        plugin_id: id.into(),
                        notice,
                    });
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

    fn flush_credit(&mut self, ingest: u64) {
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

    fn flush_sources(&mut self) {
        for source in self.sources.values_mut() {
            if let Some(target) = self.listeners.get(&source.session) {
                while let Some(event) = source.queued.pop_front() {
                    match target.try_send(event) {
                        Ok(()) => {}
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
            }
        }
    }

    fn read_item(&mut self, id: &str, request: RpcRequest) {
        let params = serde_json::from_value::<ReadItemParams>(request.params);
        let authorization = params.ok().and_then(|params| {
            let active = self.active(id)?;
            if active.reads >= 2 || request.id.as_u64().is_none() {
                return None;
            }
            let (&call, grant) = active
                .in_flight
                .iter()
                .filter(|(_, call)| {
                    call.method == ENRICH_BATCH
                        && !call.cancelled
                        && !call.abandoned.load(Ordering::Acquire)
                })
                .find_map(|(id, call)| {
                    call.grants
                        .iter()
                        .find(|grant| {
                            grant.item_id == params.item_id && grant.repr_index == params.repr_index
                        })
                        .map(|grant| (id, grant))
                })?;
            active.reads += 1;
            Some((call, grant.clone(), params.max_bytes))
        });
        let Some((call, grant, limit)) = authorization else {
            self.read_response(id, request.id, String::new(), None);
            return;
        };
        let generation = self.registry.plugins[id].worker_gen;
        let tx = self.tx.clone();
        let id = id.to_owned();
        thread::spawn(move || {
            let bytes = read_grant(&grant, limit);
            let _ = tx.send(Command::ReadReady(
                id, generation, call, request.id, grant.mime, bytes,
            ));
        });
    }

    fn read_response(&mut self, id: &str, request: RpcId, mime: String, bytes: Option<Vec<u8>>) {
        if let (Some(msg_id), Some(bytes)) = (request.as_u64(), bytes) {
            let response = RpcResponse::ok(
                request,
                json!({"mime": mime, "size": bytes.len(), "attachment_id": 0}),
            );
            let _ = self.packet(id, RpcMessage::Response(response), msg_id, vec![(0, bytes)]);
        } else {
            let response = RpcResponse::err(request, RpcError::new(-32001, "access denied"));
            let _ = self.packet(id, RpcMessage::Response(response), 0, Vec::new());
        }
    }
}

fn report(reply: Reply, result: CallResult) {
    if let Reply::User(reply) = reply {
        let _ = reply.send(result);
    }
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
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const ID: &str = "builtin:fixture";

    fn actor() -> (tempfile::TempDir, Actor) {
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
        fs::write(&worker, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
        let registry = Registry::load(&state, Some(&plugin), &[]).unwrap();
        let (tx, _rx) = mpsc::sync_channel(8);
        let mut actor = Actor::new(registry, tx);
        actor.start(ID);
        (scratch, actor)
    }

    fn writer(actor: &mut Actor, capacity: usize) -> Receiver<Packet> {
        let (tx, rx) = mpsc::sync_channel(capacity);
        actor.active(ID).unwrap().writer = Some(tx);
        rx
    }

    fn request(packet: Packet) -> RpcRequest {
        let RpcMessage::Request(request) = packet.message else {
            panic!("expected a request")
        };
        request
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
                    reply: Reply::User(tx.clone()),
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

    #[test]
    fn a_worker_reset_forgets_its_action_jobs_only() {
        let (_scratch, mut actor) = actor();
        for (plugin, job) in [(ID, "J1"), ("builtin:other", "J2")] {
            let params =
                serde_json::from_value(json!({"action_id": "save", "job_id": job})).unwrap();
            actor
                .jobs
                .execution(plugin, params, json!({"state": {"status": "running"}}))
                .unwrap();
        }
        actor.admin(Admin::Restart(ID.into())).unwrap();
        assert!(actor.jobs.owner("J1").is_err());
        assert_eq!(actor.jobs.owner("J2").unwrap(), "builtin:other");
    }
}
