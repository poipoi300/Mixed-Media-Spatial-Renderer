//! Owns the public `Supervisor` handle, call options, pending-call futures,
//! action watches, and event/failure types exposed to the rest of the host.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use spatial_api::{
    ActionJobState, ControlValues, PluginLogsResponse, PluginPreviewRequest, PluginPreviewResponse,
    PluginsListResponse,
};
use spatial_plugin_protocol::{
    HttpMethod, MemoryReservation, PluginActivityNotice, PluginsConfig, PluginsLockfile,
    RpcResponse, SourceItemsBatchParams,
};

use crate::catalog::Attachments;
use crate::registry::{Plugin, PluginChange, Registry};
use crate::scheduler::Scheduler;
use crate::session::CatalogReader;
use crate::viewer_modules::ViewerModuleCache;
use crate::wake::Wake;

use super::actor::{Actor, Admin, Call, Command, Reply};
use super::grants::ReadGrant;
use super::GRACE;

/// How the supervisor runs plugin workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorOptions {
    /// How long a new worker may take to connect, greet the host and apply
    /// its settings.
    pub startup_timeout: Duration,
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            startup_timeout: GRACE,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Activity {
        plugin_id: String,
        generation: u64,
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
    Crashed {
        attributed: bool,
        reason: String,
    },
    Unavailable(String),
    NotEnabled(String),
    Rejected(String),
    Protocol {
        code: i64,
        message: String,
    },
    MethodNotFound(String),
    /// The plugin's reply would exceed the frame size limit.
    ResponseTooLarge(String),
    TimedOut,
    Cancelled,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crashed { reason, .. }
            | Self::Unavailable(reason)
            | Self::NotEnabled(reason)
            | Self::Rejected(reason)
            | Self::Protocol {
                message: reason, ..
            }
            | Self::MethodNotFound(reason)
            | Self::ResponseTooLarge(reason) => f.write_str(reason),
            Self::TimedOut => f.write_str("Plugin request timed out"),
            Self::Cancelled => f.write_str("Plugin request cancelled"),
        }
    }
}

impl std::error::Error for Failure {}

pub(super) type CallResult = std::result::Result<Value, Failure>;

pub struct PendingCall {
    pub id: u64,
    plugin: String,
    rx: Receiver<CallResult>,
    tx: SyncSender<Command>,
    settled: bool,
    abandoned: Arc<std::sync::atomic::AtomicBool>,
}

impl PendingCall {
    #[cfg(test)]
    pub(crate) fn mock_settled() -> Self {
        let (tx, _cmd_rx) = mpsc::sync_channel(1);
        let (_res_tx, rx) = mpsc::channel();
        Self {
            id: 0,
            plugin: String::new(),
            rx,
            tx,
            settled: true,
            abandoned: Arc::default(),
        }
    }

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
        let result = self.rx.recv_timeout(timeout).map_err(|error| match error {
            RecvTimeoutError::Timeout => Failure::TimedOut,
            RecvTimeoutError::Disconnected => Failure::Unavailable("Supervisor stopped".into()),
        })?;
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

pub(super) fn decode<T: DeserializeOwned>(value: Value) -> std::result::Result<T, Failure> {
    serde_json::from_value(value).map_err(|error| Failure::Rejected(error.to_string()))
}

#[derive(Clone)]
pub struct Supervisor {
    handle: Arc<Handle>,
}

struct Handle {
    tx: SyncSender<Command>,
    ids: AtomicU64,
    plugins_rev: Arc<AtomicU64>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Stop);
    }
}

/// Result of atomically validating live settings, publishing a lockfile, and
/// activating a [`PluginChange`] on the supervisor's admin thread.
pub enum PublishOutcome {
    Applied {
        plugins: PluginsListResponse,
        publication: crate::pkgmgr::lockfile::Publication,
    },
    ConfigChanged(PluginsConfig),
}

pub(super) type CommitLock = Box<
    dyn FnOnce() -> Result<(crate::pkgmgr::lockfile::Publication, bool, BTreeSet<String>)> + Send,
>;

pub(crate) struct ActionWatch {
    supervisor: Supervisor,
    job_id: String,
    wake: Receiver<()>,
    latest: Arc<Mutex<Option<ActionJobState>>>,
}

pub(super) struct ActionListener {
    pub(super) plugin_id: String,
    pub(super) wake: SyncSender<()>,
    pub(super) latest: Arc<Mutex<Option<ActionJobState>>>,
}

impl ActionWatch {
    pub(crate) fn recv(&self, deadline: Instant) -> Option<ActionJobState> {
        loop {
            self.wake
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()?;
            if let Some(state) = self.latest.lock().expect("action update").take() {
                return Some(state);
            }
        }
    }
}

impl Drop for ActionWatch {
    fn drop(&mut self) {
        let _ = self
            .supervisor
            .send(Command::UnlistenAction(self.job_id.clone()));
    }
}

impl Supervisor {
    pub fn start(state_dir: &Path, bundled: Option<&Path>, paths: &[PathBuf]) -> Result<Self> {
        Self::start_with_options(state_dir, bundled, paths, SupervisorOptions::default())
    }

    pub fn start_with_options(
        state_dir: &Path,
        bundled: Option<&Path>,
        paths: &[PathBuf],
        options: SupervisorOptions,
    ) -> Result<Self> {
        let registry = Registry::load(state_dir, bundled, paths)?;
        let (tx, rx) = mpsc::sync_channel(256);
        let mut actor = Actor::new(registry, tx.clone(), options);
        let plugins_rev = actor.plugins_rev.clone();
        thread::Builder::new()
            .name("spatial-plugin-supervisor".into())
            .spawn(move || actor.run(&rx))?;
        Ok(Self {
            handle: Arc::new(Handle {
                tx,
                ids: AtomicU64::new(1),
                plugins_rev,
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
            .map_err(|_| Failure::Unavailable("Supervisor stopped".into()).into())
    }

    pub(crate) fn plugins_rev(&self) -> u64 {
        self.handle.plugins_rev.load(Ordering::Acquire)
    }

    pub(crate) fn discovery_providers(&self) -> Result<crate::discovery::Providers> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Discovery(tx))?;
        rx.recv().context("Supervisor stopped")
    }
    pub fn plugins(&self) -> Result<Vec<Plugin>> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Plugins(tx))?;
        rx.recv().context("Supervisor stopped")
    }

    pub(crate) fn plugins_with_rev(&self) -> Result<(u64, Vec<Plugin>)> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::PluginsWithRev(tx))?;
        rx.recv().context("Supervisor stopped")
    }

    pub(crate) fn http_route(&self, method: HttpMethod, path: &str) -> Result<Option<String>> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::HttpRoute(method, path.to_owned(), tx))?;
        rx.recv().context("Supervisor stopped")
    }

    pub(crate) fn attach_catalog(&self, catalog: CatalogReader) -> Result<()> {
        self.send(Command::AttachCatalog(catalog))
    }

    pub(crate) fn attach_scheduler(&self, scheduler: Scheduler) -> Result<()> {
        self.send(Command::AttachScheduler(scheduler))
    }

    pub(crate) fn attach_viewer_cache(&self, cache: Arc<ViewerModuleCache>) -> Result<()> {
        self.send(Command::AttachViewerCache(cache))
    }

    pub(crate) fn notify(&self, plugin: &str, method: &str, params: &impl Serialize) -> Result<()> {
        self.send(Command::Notify(
            plugin.into(),
            method.into(),
            serde_json::to_value(params)?,
        ))
    }

    pub(crate) fn send_host_rpc_reply(
        &self,
        plugin_id: &str,
        worker_gen: u64,
        response: RpcResponse,
    ) {
        let _ = self.send(Command::HostRpcReady(
            plugin_id.into(),
            worker_gen,
            response,
        ));
    }

    /// The bundled copies of the `builtin:` plugins, including those an
    /// installed update currently runs in place of.
    pub fn bundled_plugins(&self) -> Result<Vec<Plugin>> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Bundled(tx))?;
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

    /// Runs `commit` and activates `change` only if every upserted plugin's
    /// live settings still match the probed snapshot carried in `change`.
    pub fn publish_change(
        &self,
        change: PluginChange,
        commit: impl FnOnce() -> Result<(crate::pkgmgr::lockfile::Publication, bool, BTreeSet<String>)>
            + Send
            + 'static,
    ) -> Result<PublishOutcome> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::PublishChange(change, Box::new(commit), tx))?;
        rx.recv().context("Supervisor stopped")?
    }

    pub fn subscribe(&self, session: u64) -> Result<Receiver<Event>> {
        self.subscribe_with_wake(session, Wake::noop())
    }

    pub(crate) fn subscribe_with_wake(&self, session: u64, wake: Wake) -> Result<Receiver<Event>> {
        let (tx, rx) = mpsc::sync_channel(64);
        self.send(Command::Subscribe(session, tx, wake))?;
        Ok(rx)
    }

    pub fn unsubscribe(&self, session: u64) {
        let _ = self.send(Command::Unsubscribe(session));
    }

    pub(crate) fn watch_action(&self, plugin: &str, job_id: &str) -> Result<ActionWatch> {
        let (tx, wake) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(None));
        self.send(Command::ListenAction(
            job_id.into(),
            ActionListener {
                plugin_id: plugin.into(),
                wake: tx,
                latest: latest.clone(),
            },
        ))?;
        Ok(ActionWatch {
            supervisor: self.clone(),
            job_id: job_id.into(),
            wake,
            latest,
        })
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

    pub fn viewer_presence(&self, session: u64, connected: bool) {
        let _ = self.send(Command::ViewerPresence(session, connected));
    }

    pub fn yield_ack(&self, session: u64, id: &str, generation: u64, request: u64) {
        let _ = self.send(Command::YieldAck(session, id.into(), generation, request));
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
        self.call_with_wake(plugin, method, params, options, None)
    }

    pub(crate) fn call_with_wake(
        &self,
        plugin: &str,
        method: &str,
        params: &impl Serialize,
        options: CallOptions,
        wake: Option<Wake>,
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
            reply: Reply::User(tx, wake),
            abandoned: abandoned.clone(),
        };
        self.send(Command::Call(plugin.into(), call))?;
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
