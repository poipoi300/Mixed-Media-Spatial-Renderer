use std::collections::HashMap;
use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::thread;

use anyhow::{ensure, Context};
use crossbeam_channel::{bounded, select_biased, Receiver};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::context::{Connection, Outgoing};
use crate::protocol::content::methods::*;
use crate::protocol::*;
use crate::{
    connect_from_env, rpc_failure, unsupported, ActionHandler, AttachmentMap, CancelToken,
    EnricherHandler, HttpHandler, LayoutHandler, PluginContext, PluginIdentity, PluginLifecycle,
    Result, RpcFailure, SourceHandler,
};

const MAX_ACTIVE_REQUESTS: usize = 64;

pub struct PluginServer {
    identity: PluginIdentity,
    lifecycle: Arc<dyn PluginLifecycle>,
    source: Option<Arc<dyn SourceHandler>>,
    enricher: Option<Arc<dyn EnricherHandler>>,
    layout: Option<Arc<dyn LayoutHandler>>,
    action: Option<Arc<dyn ActionHandler>>,
    http: Option<Arc<dyn HttpHandler>>,
}

impl PluginServer {
    pub fn new(lifecycle: impl PluginLifecycle) -> Self {
        Self {
            identity: PluginIdentity::from_env(),
            lifecycle: Arc::new(lifecycle),
            source: None,
            enricher: None,
            layout: None,
            action: None,
            http: None,
        }
    }

    pub fn with_identity(mut self, identity: PluginIdentity) -> Self {
        self.identity = identity;
        self
    }

    pub fn with_source(mut self, handler: impl SourceHandler) -> Self {
        self.source = Some(Arc::new(handler));
        self
    }

    pub fn with_enricher(mut self, handler: impl EnricherHandler) -> Self {
        self.enricher = Some(Arc::new(handler));
        self
    }

    pub fn with_layout(mut self, handler: impl LayoutHandler) -> Self {
        self.layout = Some(Arc::new(handler));
        self
    }

    pub fn with_action(mut self, handler: impl ActionHandler) -> Self {
        self.action = Some(Arc::new(handler));
        self
    }

    pub fn with_http(mut self, handler: impl HttpHandler) -> Self {
        self.http = Some(Arc::new(handler));
        self
    }

    pub fn run(self) -> Result<()> {
        let (reader, writer) = connect_from_env()?;
        self.run_over_streams(reader, writer)
    }

    pub fn run_over_streams(
        self,
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> Result<()> {
        enum Exit {
            Reader(Result<()>),
            Writer(Result<()>),
        }

        let (outgoing, messages) = bounded(64);
        let (control, priority) = bounded(16);
        let (finished, exits) = mpsc::channel();
        let connection = Arc::new(Connection::new(outgoing, control));
        let writer_exit = finished.clone();
        thread::Builder::new()
            .name("plugin-rpc-writer".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    write_messages(writer, messages, priority)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("plugin RPC writer panicked")));
                let _ = writer_exit.send(Exit::Writer(result));
            })?;

        let reader_connection = Arc::clone(&connection);
        let started = thread::Builder::new()
            .name("plugin-rpc-reader".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    Arc::new(self).read_messages(reader, &reader_connection)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("plugin RPC reader panicked")));
                let _ = finished.send(Exit::Reader(result));
            });
        if let Err(error) = started {
            connection.stop_writer();
            return Err(error.into());
        }

        let result = exits.recv()?;
        connection.close();
        match result {
            Exit::Writer(result) => result,
            Exit::Reader(result) => {
                connection.stop_writer();
                match exits.recv()? {
                    Exit::Writer(writer) => result.and(writer),
                    Exit::Reader(_) => unreachable!("one reader"),
                }
            }
        }
    }

    fn read_messages(
        self: Arc<Self>,
        mut reader: impl Read,
        connection: &Arc<Connection>,
    ) -> Result<()> {
        let budget = MemoryBudget::default_plugin();
        let mut buffered = HashMap::<u64, AttachmentMap>::new();
        let mut identity = Arc::new(self.identity.clone());
        while let Some(frame) = read_frame(&mut reader, Some(&budget))? {
            if connection.state.lock().unwrap().closed {
                break;
            }
            if frame.kind == FrameKind::BinaryAttachment {
                let (header, _) = frame.decode_attachment()?;
                buffered
                    .entry(header.msg_id)
                    .or_default()
                    .insert_frame(header.attachment_id, frame)?;
                continue;
            }
            let message = frame.decode_json_rpc()?;
            match message {
                RpcMessage::Response(response) => {
                    let attachments = take_attachments(&mut buffered, &response.id);
                    connection.reply_to_callback(response, attachments);
                }
                RpcMessage::Notification(notice) if notice.method == PLUGIN_SHUTDOWN => {
                    self.shutdown(connection, identity)?;
                    break;
                }
                RpcMessage::Notification(notice) => self.notification(connection, notice),
                RpcMessage::Request(request) => {
                    let attachments = take_attachments(&mut buffered, &request.id);
                    match request.method.as_str() {
                        PLUGIN_HEARTBEAT => {
                            connection.send_control(rpc_response(request.id, Ok(json!({}))))?
                        }
                        PLUGIN_HELLO => {
                            let result = self.hello(&mut identity, request.params);
                            reply(connection, request.id, result)?;
                        }
                        PLUGIN_SHUTDOWN => {
                            let result = self.shutdown(connection, identity);
                            connection.send_response(rpc_response(
                                request.id,
                                result.and_then(|()| value(())),
                            ))?;
                            break;
                        }
                        CANCEL_REQUEST => {
                            let result = params::<CancelParams>(request.params).map(|params| {
                                cancel_request(connection, params.request_id);
                                Value::Null
                            });
                            reply(connection, request.id, result)?;
                        }
                        _ => {
                            self.start_request(connection, &identity, request, frame, attachments)?
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn hello(&self, identity: &mut Arc<PluginIdentity>, message: Value) -> Result<Value> {
        let hello: PluginHelloParams = params(message)?;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(rpc_failure(
                RpcError::INVALID_PARAMS,
                "unsupported plugin protocol version",
            ));
        }
        Arc::make_mut(identity).apply_hello(&hello)?;
        value(PluginHelloResult {
            protocol_version: PROTOCOL_VERSION,
            plugin_version: self.lifecycle.plugin_version().to_owned(),
            capabilities: self.lifecycle.capabilities(),
            cache_version: self.lifecycle.cache_version().map(str::to_owned),
        })
    }

    fn shutdown(&self, connection: &Arc<Connection>, identity: Arc<PluginIdentity>) -> Result<()> {
        connection.close();
        let ctx = PluginContext::new(
            Arc::clone(connection),
            identity,
            CancelToken::default(),
            None,
        );
        self.lifecycle.shutdown(&ctx)
    }

    fn notification(&self, connection: &Connection, notice: RpcNotification) {
        #[derive(Deserialize)]
        struct Credit {
            ingest_id: u64,
            credits: u32,
        }
        #[derive(Deserialize)]
        struct YieldAck {
            seq: u64,
        }

        match notice.method.as_str() {
            CANCEL_REQUEST => {
                if let Ok(params) = params::<CancelParams>(notice.params) {
                    cancel_request(connection, params.request_id);
                }
            }
            "source.credit" => {
                if let Ok(credit) = params::<Credit>(notice.params) {
                    let mut state = connection.state.lock().unwrap();
                    if let Some(available) = state.credits.get_mut(&credit.ingest_id) {
                        *available = available.saturating_add(credit.credits);
                        connection.changed.notify_all();
                    }
                }
            }
            "source.release" => {
                if let (Some(source), Some(id)) =
                    (&self.source, notice.params["ingest_id"].as_u64())
                {
                    {
                        let state = connection.state.lock().unwrap();
                        if let Some(cancel) = state
                            .ingest_requests
                            .get(&id)
                            .and_then(|id| state.active.get(id))
                        {
                            cancel.cancel();
                            connection.changed.notify_all();
                        }
                    }
                    source.release_ingest(id);
                }
            }
            "host.yield_ack" => {
                if let Ok(ack) = params::<YieldAck>(notice.params) {
                    if connection.yield_ack.fetch_max(ack.seq, Ordering::AcqRel) < ack.seq {
                        let lifecycle = Arc::clone(&self.lifecycle);
                        thread::spawn(move || lifecycle.on_yield_ack(ack.seq));
                    }
                }
            }
            _ => {}
        }
    }

    fn start_request(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        identity: &Arc<PluginIdentity>,
        request: RpcRequest,
        frame: Frame,
        attachments: AttachmentMap,
    ) -> Result<()> {
        let ingest = if request.method == SOURCE_INGEST {
            match params::<SourceIngestParams>(request.params.clone()) {
                Ok(ingest) => Some((ingest.ingest_id, ingest.credit_window)),
                Err(error) => return reply(connection, request.id, Err(error)),
            }
        } else {
            None
        };

        let cancel = CancelToken::default();
        {
            let mut state = connection.state.lock().unwrap();
            ensure!(!state.closed, "plugin connection closed");
            if state.active.contains_key(&request.id) {
                return reply(
                    connection,
                    request.id,
                    Err(rpc_failure(
                        RpcError::INVALID_REQUEST,
                        "duplicate RPC request ID",
                    )),
                );
            }
            if state.active.len() >= MAX_ACTIVE_REQUESTS {
                return reply(
                    connection,
                    request.id,
                    Err(rpc_failure(
                        RpcError::INTERNAL_ERROR,
                        "too many active plugin requests",
                    )),
                );
            }
            if let Some((id, window)) = ingest {
                if state.credits.contains_key(&id) {
                    return reply(
                        connection,
                        request.id,
                        Err(rpc_failure(RpcError::INVALID_PARAMS, "duplicate ingest ID")),
                    );
                }
                state.credits.insert(id, window);
                state.ingest_requests.insert(id, request.id.clone());
            }
            state.active.insert(request.id.clone(), cancel.clone());
        }
        let ingest_id = ingest.map(|(id, _)| id);
        let ctx = PluginContext::new(
            Arc::clone(connection),
            Arc::clone(identity),
            cancel,
            ingest_id,
        );
        let server = Arc::clone(self);
        let handler_connection = Arc::clone(connection);
        let id = request.id.clone();
        let start_id = id.clone();
        let started = thread::Builder::new()
            .name("plugin-rpc-handler".into())
            .spawn(move || {
                // Retain the budget reservation until this message is done.
                let _frame = frame;
                let result = catch_unwind(AssertUnwindSafe(|| {
                    ctx.cancel_token().check()?;
                    server.dispatch(&ctx, request, attachments)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("plugin handler panicked")));

                let mut state = handler_connection.state.lock().unwrap();
                if let Some(id) = ingest_id {
                    state.credits.remove(&id);
                    state.ingest_requests.remove(&id);
                    handler_connection.changed.notify_all();
                }
                let closed = state.closed;
                state.active.remove(&id);
                drop(state);
                if !closed {
                    let result = ctx.cancel_token().check().and(result);
                    let response = rpc_response(id.clone(), result);
                    if let Err(error) = handler_connection.send(response) {
                        let _ = handler_connection.send_control(rpc_response(id, Err(error)));
                    }
                }
            });
        if let Err(error) = started {
            let mut state = connection.state.lock().unwrap();
            state.active.remove(&start_id);
            if let Some(id) = ingest_id {
                state.credits.remove(&id);
                state.ingest_requests.remove(&id);
            }
            return reply(connection, start_id, Err(error.into()));
        }
        Ok(())
    }

    fn dispatch(
        &self,
        ctx: &PluginContext,
        request: RpcRequest,
        attachments: AttachmentMap,
    ) -> Result<Value> {
        let cancel = ctx.cancel_token();
        let method = request.method.as_str();
        let input = request.params;
        match method {
            PLUGIN_CONFIGURE => {
                let config: PluginConfigureParams = params(input)?;
                let rev = config.config_rev;
                self.lifecycle.configure(ctx, config)?;
                ctx.cancel_token().check()?;
                ctx.update_config_rev(rev);
                value(())
            }
            PLUGIN_HEALTH => value(self.lifecycle.health(ctx)?),
            HTTP_HANDLE => value(handler(&self.http, method)?.handle(ctx, params(input)?)?),
            SOURCE_SCHEMA => value(handler(&self.source, method)?.schema(ctx)?),
            SOURCE_VALIDATE => value(handler(&self.source, method)?.validate(ctx, params(input)?)?),
            SOURCE_INGEST => {
                value(handler(&self.source, method)?.ingest(ctx, cancel, params(input)?)?)
            }
            MEDIA_RESOLVE_STREAM => {
                value(handler(&self.source, method)?.resolve_stream(ctx, cancel, params(input)?)?)
            }
            MEDIA_DOWNLOAD => {
                value(handler(&self.source, method)?.download(ctx, cancel, params(input)?)?)
            }
            MEDIA_FETCH => {
                value(handler(&self.source, method)?.fetch(ctx, cancel, params(input)?)?)
            }
            ENRICH_BATCH => {
                let batch: EnrichBatchParams = params(input)?;
                let request_id = batch.request_id;
                let mut result = handler(&self.enricher, method)?.enrich(ctx, cancel, batch)?;
                for output in &mut result.results {
                    output.request_id = request_id;
                }
                value(result)
            }
            LAYOUT_PROJECT => value(handler(&self.layout, method)?.project(
                ctx,
                cancel,
                params(input)?,
                attachments,
            )?),
            ACTION_LIST => value(handler(&self.action, method)?.list(ctx)?),
            ACTION_STATE => value(handler(&self.action, method)?.state(ctx, params(input)?)?),
            ACTION_EXECUTE => {
                value(handler(&self.action, method)?.execute(ctx, cancel, params(input)?)?)
            }
            ACTION_CANCEL => value(handler(&self.action, method)?.cancel(ctx, params(input)?)?),
            _ => unsupported(method),
        }
    }
}

fn cancel_request(connection: &Connection, id: RpcId) {
    if let Some(cancel) = connection.state.lock().unwrap().active.get(&id) {
        cancel.cancel();
        connection.changed.notify_all();
    }
}

fn take_attachments(buffer: &mut HashMap<u64, AttachmentMap>, id: &RpcId) -> AttachmentMap {
    match id {
        RpcId::Number(id) => buffer.remove(id).unwrap_or_default(),
        RpcId::String(_) => AttachmentMap::default(),
    }
}

fn handler<'a, T: ?Sized>(handler: &'a Option<Arc<T>>, method: &str) -> Result<&'a T> {
    match handler.as_deref() {
        Some(handler) => Ok(handler),
        None => unsupported(method),
    }
}

fn params<T: DeserializeOwned>(input: Value) -> Result<T> {
    serde_json::from_value(input)
        .map_err(|error| rpc_failure(RpcError::INVALID_PARAMS, error.to_string()))
}

fn value(result: impl Serialize) -> Result<Value> {
    Ok(serde_json::to_value(result)?)
}

fn reply(connection: &Connection, id: RpcId, result: Result<Value>) -> Result<()> {
    connection.send_control(rpc_response(id, result))
}

fn rpc_response(id: RpcId, result: Result<Value>) -> RpcMessage {
    let response = match result {
        Ok(value) => RpcResponse::ok(id, value),
        Err(error) => {
            let code = error
                .downcast_ref::<RpcFailure>()
                .map_or(RpcError::INTERNAL_ERROR, |error| error.code);
            RpcResponse::err(id, RpcError::new(code, format!("{error:#}")))
        }
    };
    RpcMessage::Response(response)
}

fn write_messages(
    mut writer: impl Write,
    messages: Receiver<Outgoing>,
    priority: Receiver<RpcMessage>,
) -> Result<()> {
    loop {
        select_biased! {
            recv(priority) -> message => {
                write_json_rpc(&mut writer, &message.context("plugin connection closed")?)?;
            }
            recv(messages) -> message => {
                match message {
                    Ok(Outgoing::Message(packet)) => write_frame(&mut writer, FrameKind::JsonRpc, &packet.payload)?,
                    Ok(Outgoing::Close) | Err(_) => break,
                }
            }
        }
    }
    writer.flush().context("flush plugin connection")
}
