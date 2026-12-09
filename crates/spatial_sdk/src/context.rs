use std::collections::HashMap;
use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context};
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::protocol::content::methods;
use crate::protocol::{
    CatalogSnapshot, CatalogSnapshotParams, MemoryBudget, MemoryReservation, PluginActivityNotice,
    PluginHelloParams, RpcError, RpcId, RpcMessage, RpcNotification, RpcRequest, RpcResponse,
    SourceItemsBatchParams, MAX_FRAME_BYTES,
};
use crate::{rpc_failure, AttachmentMap, CancelToken, Result};

const CANCEL_POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Default)]
pub struct PluginIdentity {
    pub plugin_id: String,
    pub alias: String,
    pub plugin_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl PluginIdentity {
    pub fn from_env() -> Self {
        Self {
            plugin_id: env::var("SPATIAL_PLUGIN_ID").unwrap_or_default(),
            alias: env::var("SPATIAL_PLUGIN_ALIAS").unwrap_or_default(),
            plugin_dir: env::var_os("SPATIAL_PLUGIN_DIR")
                .map(PathBuf::from)
                .unwrap_or_default(),
            data_dir: env::var_os("SPATIAL_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_default(),
        }
    }

    pub(crate) fn apply_hello(&mut self, hello: &PluginHelloParams) -> Result<()> {
        ensure!(
            self.plugin_id.is_empty() || self.plugin_id == hello.plugin_id,
            "host plugin ID differs from launch identity"
        );
        ensure!(
            self.alias.is_empty() || self.alias == hello.alias,
            "host alias differs from launch identity"
        );
        self.plugin_id.clone_from(&hello.plugin_id);
        self.alias.clone_from(&hello.alias);
        if self.data_dir.as_os_str().is_empty() {
            self.data_dir = PathBuf::from(&hello.data_dir);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ReadItemData {
    pub mime: String,
    pub bytes: Vec<u8>,
}

type CallbackReply = (RpcResponse, AttachmentMap);

pub(crate) enum Outgoing {
    Message(Packet),
    Close,
}

pub(crate) struct Packet {
    pub payload: Vec<u8>,
    _reservation: MemoryReservation,
}

#[derive(Default)]
pub(crate) struct ConnectionState {
    pub closed: bool,
    pub active: HashMap<RpcId, CancelToken>,
    pub credits: HashMap<u64, u32>,
    pub ingest_requests: HashMap<u64, RpcId>,
    callbacks: HashMap<RpcId, mpsc::Sender<CallbackReply>>,
}

pub(crate) struct Connection {
    pub state: Mutex<ConnectionState>,
    pub changed: Condvar,
    pub config_rev: AtomicU64,
    pub yield_ack: AtomicU64,
    // Use a separate range from host-initiated requests for in-flight attachments.
    next_id: AtomicU64,
    budget: MemoryBudget,
    outgoing: Sender<Outgoing>,
    control: Sender<RpcMessage>,
}

impl Connection {
    pub fn new(outgoing: Sender<Outgoing>, control: Sender<RpcMessage>) -> Self {
        Self {
            state: Mutex::new(ConnectionState::default()),
            changed: Condvar::new(),
            config_rev: AtomicU64::new(0),
            yield_ack: AtomicU64::new(0),
            next_id: AtomicU64::new(1 << 63),
            budget: MemoryBudget::default_plugin(),
            outgoing,
            control,
        }
    }

    fn encode(&self, message: RpcMessage) -> Result<Packet> {
        let mut payload = BoundedPayload::default();
        if let Err(error) = serde_json::to_writer(&mut payload, &message) {
            if payload.overflowed {
                // A typed code lets the host ask again for less.
                return Err(rpc_failure(RpcError::FRAME_TOO_LARGE, OVERSIZED_FRAME));
            }
            return Err(error.into());
        }
        let reservation = self.budget.try_reserve(payload.bytes.capacity())?;
        Ok(Packet {
            payload: payload.bytes,
            _reservation: reservation,
        })
    }

    fn try_send(&self, packet: Packet) -> Result<()> {
        self.outgoing
            .try_send(Outgoing::Message(packet))
            .map_err(|error| anyhow::anyhow!("cannot queue plugin message: {error}"))
    }

    pub fn send(&self, message: RpcMessage) -> Result<()> {
        self.try_send(self.encode(message)?)
    }

    pub fn send_response(&self, message: RpcMessage) -> Result<()> {
        let packet = self.encode(message)?;
        self.outgoing
            .send(Outgoing::Message(packet))
            .context("plugin connection closed")
    }

    pub fn send_control(&self, message: RpcMessage) -> Result<()> {
        self.control
            .try_send(message)
            .map_err(|error| anyhow::anyhow!("cannot queue plugin control message: {error}"))
    }

    pub fn reply_to_callback(&self, response: RpcResponse, attachments: AttachmentMap) {
        if let Some(reply) = self.state.lock().unwrap().callbacks.remove(&response.id) {
            let _ = reply.send((response, attachments));
        }
    }

    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        for cancel in state.active.values() {
            cancel.cancel();
        }
        state.callbacks.clear();
        self.changed.notify_all();
    }

    pub fn stop_writer(&self) {
        let _ = self.outgoing.send(Outgoing::Close);
    }
}

/// A reusable connection handle scoped to the current handler's cancellation token.
#[derive(Clone)]
pub struct PluginContext {
    connection: Arc<Connection>,
    identity: Arc<PluginIdentity>,
    cancel: CancelToken,
    ingest_id: Option<u64>,
}

impl PluginContext {
    pub(crate) fn new(
        connection: Arc<Connection>,
        identity: Arc<PluginIdentity>,
        cancel: CancelToken,
        ingest_id: Option<u64>,
    ) -> Self {
        Self {
            connection,
            identity,
            cancel,
            ingest_id,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.identity.plugin_id
    }

    pub fn alias(&self) -> &str {
        &self.identity.alias
    }

    pub fn plugin_dir(&self) -> &Path {
        &self.identity.plugin_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.identity.data_dir
    }

    pub fn config_rev(&self) -> u64 {
        self.connection.config_rev.load(Ordering::Acquire)
    }

    pub(crate) fn update_config_rev(&self, rev: u64) {
        self.connection.config_rev.store(rev, Ordering::Release);
    }

    pub fn last_yield_ack(&self) -> u64 {
        self.connection.yield_ack.load(Ordering::Acquire)
    }

    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    pub fn send_action_update(&self, update: crate::protocol::content::ActionUpdate) -> Result<()> {
        self.notify(methods::ACTION_UPDATE, update)
    }

    pub fn send_activity(&self, notice: PluginActivityNotice) -> Result<()> {
        self.notify(methods::PLUGIN_ACTIVITY, notice)
    }

    /// Publishes a shared GPU request and returns its connection-wide acknowledgement ID.
    pub fn request_gpu_yield(&self, mut notice: PluginActivityNotice) -> Result<u64> {
        let request = self.connection.next_id.fetch_add(1, Ordering::Relaxed);
        notice.yield_request = Some(request);
        self.send_activity(notice)?;
        Ok(request)
    }

    pub fn log(&self, level: &str, message: &str) -> Result<()> {
        self.notify("plugin.log", json!({ "level": level, "message": message }))
    }

    pub fn send_source_items(&self, batch: SourceItemsBatchParams) -> Result<()> {
        self.send_source_items_until(batch, None)
    }

    pub fn send_source_items_until(
        &self,
        batch: SourceItemsBatchParams,
        deadline: Option<Instant>,
    ) -> Result<()> {
        ensure!(
            self.ingest_id == Some(batch.ingest_id),
            "source batch does not belong to this ingest"
        );
        let ingest_id = batch.ingest_id;
        let packet = self
            .connection
            .encode(RpcMessage::Notification(RpcNotification::new(
                methods::SOURCE_ITEMS,
                serde_json::to_value(batch)?,
            )))?;
        let mut state = self.connection.state.lock().unwrap();
        loop {
            let wait = wait_interval(&self.cancel, deadline)?;
            ensure!(!state.closed, "plugin connection closed");
            let available = state
                .credits
                .get_mut(&ingest_id)
                .context("ingest has finished")?;
            if *available > 0 {
                self.connection.try_send(packet)?;
                *available -= 1;
                return Ok(());
            }
            state = self.connection.changed.wait_timeout(state, wait).unwrap().0;
        }
    }

    pub fn read_item(
        &self,
        item_id: u64,
        repr_index: usize,
        max_bytes: Option<usize>,
    ) -> Result<ReadItemData> {
        self.read_item_until(item_id, repr_index, max_bytes, None)
    }

    pub fn read_item_until(
        &self,
        item_id: u64,
        repr_index: usize,
        max_bytes: Option<usize>,
        deadline: Option<Instant>,
    ) -> Result<ReadItemData> {
        let (result, mut attachments) = self.callback(
            "host.read_item",
            json!({ "item_id": item_id, "repr_index": repr_index, "max_bytes": max_bytes }),
            deadline,
        )?;
        #[derive(Deserialize)]
        struct Metadata {
            mime: String,
            size: usize,
            attachment_id: u32,
        }
        let metadata: Metadata = serde_json::from_value(result.context("missing item metadata")?)?;
        ensure!(metadata.attachment_id == 0, "unexpected item attachment ID");
        let bytes = attachments.remove(0).context("missing item attachment")?;
        ensure!(
            bytes.len() == metadata.size,
            "item attachment size mismatch"
        );
        ensure!(
            max_bytes.is_none_or(|max| bytes.len() <= max),
            "item attachment exceeds requested maximum"
        );
        Ok(ReadItemData {
            mime: metadata.mime,
            bytes,
        })
    }

    /// Reads one page or keyed record from the requested session, or the latest live session.
    /// Use the returned session ID and cursor to continue reading the same session.
    /// A missing session returns `None`. The manifest must declare `catalog_read`.
    pub fn catalog_snapshot(
        &self,
        params: CatalogSnapshotParams,
    ) -> Result<Option<CatalogSnapshot>> {
        let (result, _) = self.callback(methods::HOST_CATALOG_SNAPSHOT, json!(params), None)?;
        Ok(serde_json::from_value(result.unwrap_or(Value::Null))?)
    }

    fn callback(
        &self,
        method: &str,
        params: Value,
        deadline: Option<Instant>,
    ) -> Result<(Option<Value>, AttachmentMap)> {
        self.cancel.check()?;
        let id = self.connection.next_id.fetch_add(1, Ordering::Relaxed);
        let rpc_id = RpcId::Number(id);
        let (sender, receiver) = mpsc::channel();
        {
            let mut state = self.connection.state.lock().unwrap();
            ensure!(!state.closed, "plugin connection closed");
            state.callbacks.insert(rpc_id.clone(), sender);
        }
        let _pending = PendingCallback {
            connection: &self.connection,
            id: rpc_id,
        };
        self.connection
            .send(RpcMessage::Request(RpcRequest::new(id, method, params)))?;
        let (response, attachments) = loop {
            let interval = wait_interval(&self.cancel, deadline)?;
            match receiver.recv_timeout(interval) {
                Ok(reply) => break reply,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => return Err(error).context("plugin connection closed"),
            }
        };
        self.cancel.check()?;
        if let Some(error) = response.error {
            return Err(rpc_failure(error.code, error.message));
        }
        Ok((response.result, attachments))
    }

    fn notify(&self, method: &str, params: impl Serialize) -> Result<()> {
        self.connection
            .send(RpcMessage::Notification(RpcNotification::new(
                method,
                serde_json::to_value(params)?,
            )))
    }
}

fn wait_interval(cancel: &CancelToken, deadline: Option<Instant>) -> Result<Duration> {
    cancel.check()?;
    let Some(deadline) = deadline else {
        return Ok(CANCEL_POLL);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "plugin call timed out");
    Ok(remaining.min(CANCEL_POLL))
}

struct PendingCallback<'a> {
    connection: &'a Connection,
    id: RpcId,
}

impl Drop for PendingCallback<'_> {
    fn drop(&mut self) {
        self.connection
            .state
            .lock()
            .unwrap()
            .callbacks
            .remove(&self.id);
    }
}

const OVERSIZED_FRAME: &str = "plugin frame exceeds maximum payload size";

#[derive(Default)]
struct BoundedPayload {
    bytes: Vec<u8>,
    overflowed: bool,
}

impl Write for BoundedPayload {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FRAME_BYTES - self.bytes.len() {
            self.overflowed = true;
            return Err(io::Error::other(OVERSIZED_FRAME));
        }
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
