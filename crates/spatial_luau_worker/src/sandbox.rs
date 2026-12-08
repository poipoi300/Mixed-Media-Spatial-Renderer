use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, LuaOptions, LuaSerdeExt, StdLib, Table, Value, VmState};
use serde::Deserialize;
use spatial_sdk::api::SourceEntry;
use spatial_sdk::protocol::{
    Representation, RepresentationAccess, SourceItem, SourceItemsBatchParams,
};
use spatial_sdk::{CancelToken, PluginContext};
use ureq::http::Method;

use crate::network::{Network, Request};
use crate::paths::{inside_roots, read_script, require_path, source_roots, validate_source_items};
use crate::LuaWorkerConfig;

const MAX_EXACT_INTEGER: u64 = (1 << 53) - 1;

#[derive(Clone)]
pub struct CallScope {
    pub deadline: Instant,
    pub context: Option<PluginContext>,
    pub grants: Arc<HashMap<u64, Representation>>,
    pub source: Option<SourceEmission>,
}

impl CallScope {
    pub fn startup(deadline: Instant) -> Self {
        Self {
            deadline,
            context: None,
            grants: Arc::default(),
            source: None,
        }
    }

    pub fn request(ctx: &PluginContext, deadline: Instant) -> Self {
        Self {
            context: Some(ctx.clone()),
            ..Self::startup(deadline)
        }
    }

    fn check(&self) -> Result<()> {
        if let Some(ctx) = &self.context {
            ctx.cancel_token().check()?;
        }
        ensure!(Instant::now() < self.deadline, "Luau call timed out");
        Ok(())
    }

    fn context(&self) -> Result<&PluginContext> {
        self.context
            .as_ref()
            .context("host callbacks are only available during a plugin call")
    }
}

pub struct ActiveCall<'a>(&'a Lua);

impl<'a> ActiveCall<'a> {
    pub fn new(lua: &'a Lua, scope: CallScope) -> Result<Self> {
        scope.check()?;
        lua.set_app_data(scope);
        Ok(Self(lua))
    }

    pub fn check(&self) -> Result<()> {
        active_call(self.0)?.check()
    }
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.remove_app_data::<CallScope>();
    }
}

fn active_call(lua: &Lua) -> Result<CallScope> {
    let scope = lua
        .app_data_ref::<CallScope>()
        .context("no Luau call is active")?;
    Ok(scope.clone())
}

#[derive(Clone)]
pub struct SourceEmission {
    pub ingest_id: u64,
    pub next_seq: Arc<AtomicU64>,
    pub entry: Option<Arc<SourceEntry>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct SourceOutput {
    pub items: Vec<SourceItem>,
    pub removals: Vec<spatial_sdk::protocol::ItemKey>,
    pub progress_message: Option<String>,
    pub warnings: Vec<String>,
}

impl SourceEmission {
    pub fn emit(
        &self,
        context: &PluginContext,
        deadline: Instant,
        output: SourceOutput,
        complete: bool,
    ) -> Result<()> {
        let mut batch = SourceItemsBatchParams {
            ingest_id: self.ingest_id,
            seq: self.next_seq.load(Ordering::Relaxed),
            items: output.items,
            removals: output.removals,
            progress_message: output.progress_message,
            warnings: output.warnings,
            complete,
        };
        let has_file = batch.items.iter().any(|item| {
            item.local_file.is_some()
                || item
                    .representations
                    .iter()
                    .any(|repr| matches!(repr.access, RepresentationAccess::FilePath { .. }))
        });
        if has_file {
            let roots = source_roots(
                self.entry
                    .as_deref()
                    .context("local source item has no source entry")?,
            )?;
            validate_source_items(&mut batch, &roots)?;
        }
        context.send_source_items_until(batch, Some(deadline))?;
        self.next_seq.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

pub fn new_lua(config: &LuaWorkerConfig, root: &Path, approved_roots: Vec<PathBuf>) -> Result<Lua> {
    let libs = StdLib::MATH | StdLib::STRING | StdLib::TABLE | StdLib::UTF8 | StdLib::BIT;
    let lua = Lua::new_with(libs, LuaOptions::default())?;
    lua.set_memory_limit(config.memory_limit_bytes)?;
    ensure!(
        lua.used_memory() < config.memory_limit_bytes,
        "Luau memory limit is below VM startup usage"
    );

    // Protected calls are omitted so a script cannot catch an interrupt and
    // resume computation past its budget.
    let allowed = [
        "_G",
        "_VERSION",
        "assert",
        "error",
        "getmetatable",
        "ipairs",
        "next",
        "pairs",
        "rawequal",
        "rawget",
        "rawlen",
        "rawset",
        "select",
        "setmetatable",
        "tonumber",
        "tostring",
        "type",
        "typeof",
        "unpack",
        "math",
        "string",
        "table",
        "utf8",
        "bit32",
    ];
    let globals = lua.globals();
    let keys = globals
        .clone()
        .pairs::<String, Value>()
        .map(|pair| pair.map(|(key, _)| key))
        .collect::<mlua::Result<Vec<_>>>()?;
    for key in keys {
        if !allowed.contains(&key.as_str()) {
            globals.raw_set(key, Value::Nil)?;
        }
    }

    lua.set_interrupt(|lua| {
        if let Some(scope) = lua.app_data_ref::<CallScope>() {
            scope.check().map_err(mlua::Error::external)?;
        }
        Ok(VmState::Continue)
    });

    let module = lua.create_table()?;
    for role in ["enricher", "source", "layout", "action"] {
        module.raw_set(
            role,
            lua.create_function(move |lua, handlers: Table| {
                let registration = lua.create_table()?;
                registration.raw_set(role, handlers)?;
                Ok(registration)
            })?,
        )?;
    }
    module.raw_set(
        "plugin",
        lua.create_function(|_, handlers: Table| Ok(handlers))?,
    )?;

    let host = lua.create_table()?;
    host.raw_set(
        "read_item",
        lua.create_function(
            move |lua, (item_id, repr_index, max_bytes): (Value, usize, Option<usize>)| {
                let result = read_item(lua, item_id, repr_index, max_bytes, &approved_roots)
                    .map_err(mlua::Error::external)?;
                Ok((lua.create_string(result.bytes)?, result.mime))
            },
        )?,
    )?;
    host.raw_set(
        "send_source_items",
        lua.create_function(|lua, value: Value| {
            let scope = active_call(lua).map_err(mlua::Error::external)?;
            let source = scope.source.as_ref().ok_or_else(|| {
                mlua::Error::runtime("source items are only allowed during ingest")
            })?;
            let output = source_output(lua, value)?;
            source
                .emit(
                    scope.context().map_err(mlua::Error::external)?,
                    scope.deadline,
                    output,
                    false,
                )
                .map_err(mlua::Error::external)
        })?,
    )?;
    host.raw_set(
        "log",
        lua.create_function(|lua, (level, message): (String, String)| {
            active_call(lua)
                .and_then(|scope| scope.context()?.log(&level, &message))
                .map_err(mlua::Error::external)
        })?,
    )?;
    host.set_readonly(true);
    globals.raw_set("host", host.clone())?;
    module.raw_set("host", host)?;

    let http = lua.create_table()?;
    let network = Network::new(config.allow_network, config.allowed_network_hosts.clone());
    let get_network = network.clone();
    http.raw_set(
        "get",
        lua.create_function(move |lua, (url, opts): (String, Option<Table>)| {
            http_request(lua, &get_network, url, Method::GET, opts)
        })?,
    )?;
    http.raw_set(
        "request",
        lua.create_function(move |lua, opts: Table| {
            let url = opts.raw_get("url")?;
            let method = opts
                .raw_get::<Option<String>>("method")?
                .unwrap_or_else(|| "GET".to_owned());
            let method = Method::from_bytes(method.as_bytes()).map_err(mlua::Error::external)?;
            http_request(lua, &network, url, method, Some(opts))
        })?,
    )?;
    http.set_readonly(true);
    module.raw_set("http", http)?;
    module.set_readonly(true);

    globals.raw_set("require", require_fn(&lua, root.to_path_buf(), module)?)?;
    lua.sandbox(true)?;
    Ok(lua)
}

fn require_fn(lua: &Lua, root: PathBuf, spatial: Table) -> mlua::Result<Function> {
    let cache = lua.create_table()?;
    let loading = Mutex::new(HashSet::new());
    lua.create_function(move |lua, name: String| {
        if name == "spatial" {
            return Ok(Value::Table(spatial.clone()));
        }
        let path = require_path(&root, &name).map_err(mlua::Error::external)?;
        let key = path
            .to_str()
            .ok_or_else(|| mlua::Error::runtime("module path is not UTF-8"))?;
        let cached: Value = cache.raw_get(key)?;
        if !cached.is_nil() {
            return Ok(cached);
        }

        {
            let mut loading = loading.lock().unwrap();
            if loading.len() >= 64 || !loading.insert(path.clone()) {
                return Err(mlua::Error::runtime(
                    "recursive or too deeply nested require",
                ));
            }
        }
        let result = load_script(lua, &path);
        loading.lock().unwrap().remove(&path);
        let value: Value = result?;
        if value.is_nil() {
            return Err(mlua::Error::runtime("module must return a value"));
        }
        cache.raw_set(key, value.clone())?;
        Ok(value)
    })
}

pub fn load_script<T: mlua::FromLuaMulti>(lua: &Lua, path: &Path) -> mlua::Result<T> {
    let source = read_script(path).map_err(mlua::Error::external)?;
    lua.load(source)
        .set_name(path.to_string_lossy())
        .set_mode(ChunkMode::Text)
        .call(())
}

fn read_item(
    lua: &Lua,
    item_id: Value,
    repr_index: usize,
    max_bytes: Option<usize>,
    approved_roots: &[PathBuf],
) -> Result<spatial_sdk::ReadItemData> {
    let scope = active_call(lua)?;
    scope.check()?;
    let item_id = wire_id(item_id)?;
    // Each item in the wire batch exposes one selected representation.
    let repr = scope
        .grants
        .get(&item_id)
        .filter(|_| repr_index == 0)
        .context("item representation is not granted for this batch")?;
    if !approved_roots.is_empty() {
        if let RepresentationAccess::FilePath { path } = &repr.access {
            let path = Path::new(path);
            ensure!(path.is_absolute(), "granted file path must be absolute");
            inside_roots(path, approved_roots)?;
        }
    }
    scope
        .context()?
        .read_item_until(item_id, repr_index, max_bytes, Some(scope.deadline))
}

pub fn id_value(lua: &Lua, id: u64) -> mlua::Result<Value> {
    if id > MAX_EXACT_INTEGER {
        return Ok(Value::String(lua.create_string(id.to_string())?));
    }
    Ok(Value::Number(id as f64))
}

fn wire_id(value: Value) -> Result<u64> {
    match value {
        Value::Integer(id) => Ok(u64::try_from(id)?),
        Value::Number(id) if id >= 0.0 && id <= MAX_EXACT_INTEGER as f64 && id.fract() == 0.0 => {
            Ok(id as u64)
        }
        Value::String(id) => Ok(id.to_str()?.parse()?),
        _ => anyhow::bail!("invalid item ID"),
    }
}

pub fn source_output(lua: &Lua, value: Value) -> mlua::Result<SourceOutput> {
    match value {
        Value::Table(table) if table.raw_len() > 0 => Ok(SourceOutput {
            items: table
                .sequence_values::<Value>()
                .map(|value| lua.from_value(value?))
                .collect::<mlua::Result<_>>()?,
            ..SourceOutput::default()
        }),
        Value::Table(table) => lua.from_value(Value::Table(table)),
        Value::Nil => Ok(SourceOutput::default()),
        _ => Err(mlua::Error::runtime("source output must be a table")),
    }
}

fn http_request(
    lua: &Lua,
    network: &Network,
    url: String,
    method: Method,
    opts: Option<Table>,
) -> mlua::Result<Table> {
    let scope = active_call(lua).map_err(mlua::Error::external)?;
    let (headers, body) = match opts {
        Some(opts) => {
            let headers: Value = opts.raw_get("headers")?;
            let headers = if headers.is_nil() {
                Default::default()
            } else {
                lua.from_value(headers)?
            };
            let body = opts
                .raw_get::<Option<mlua::LuaString>>("body")?
                .map_or_else(Vec::new, |body| body.as_bytes().to_vec());
            (headers, body)
        }
        None => Default::default(),
    };
    let cancel = scope
        .context
        .as_ref()
        .map_or_else(CancelToken::default, |ctx| ctx.cancel_token().clone());
    let response = network
        .request(
            Request {
                url,
                method,
                headers,
                body,
            },
            cancel,
            scope.deadline,
        )
        .map_err(mlua::Error::external)?;
    let output = lua.create_table()?;
    output.raw_set("status", response.status)?;
    output.raw_set("body", lua.create_string(response.body)?)?;
    output.raw_set("headers", lua.to_value(&response.headers)?)?;
    Ok(output)
}
