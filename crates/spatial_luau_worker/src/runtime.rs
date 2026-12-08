use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use mlua::{AnyUserData, Function, Lua, LuaSerdeExt, Table, UserData, Value};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use spatial_sdk::api::SourceSchema;
use spatial_sdk::protocol::content::{MediaDownloadResult, MediaResolveStreamResult};
use spatial_sdk::protocol::*;
use spatial_sdk::{
    item_result, unsupported, ActionHandler, AttachmentMap, CancelToken, EnricherHandler,
    LayoutHandler, PluginContext, PluginLifecycle, SourceHandler,
};

use crate::paths::{canonical_dirs, read_script, script_path};
use crate::sandbox::{
    id_value, load_script, new_lua, source_output, ActiveCall, CallScope, SourceEmission,
};
use crate::LuaWorkerConfig;

#[derive(Clone, Copy)]
pub enum Role {
    Source,
    Enricher,
    Layout,
    Action,
}

impl Role {
    const ALL: [Self; 4] = [Self::Source, Self::Enricher, Self::Layout, Self::Action];

    fn name(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Enricher => "enricher",
            Self::Layout => "layout",
            Self::Action => "action",
        }
    }
}

struct Vm {
    registration: Table,
    lua: Lua,
}

struct PluginInner {
    config: LuaWorkerConfig,
    vm: Mutex<Vm>,
    version: String,
    cache_version: Option<String>,
    roles: HashSet<&'static str>,
}

#[derive(Clone)]
pub struct Plugin(Arc<PluginInner>);

impl Plugin {
    pub fn load(config: LuaWorkerConfig) -> Result<Self> {
        let root = config
            .plugin_dir
            .canonicalize()
            .context("cannot resolve plugin directory")?;
        ensure!(root.is_dir(), "plugin directory must be a directory");
        let entry = script_path(&root, &config.entry)?;
        let approved_roots = canonical_dirs(&config.approved_roots)?;
        let lua = new_lua(&config, &root, approved_roots)?;
        let startup = ActiveCall::new(&lua, CallScope::startup(config.deadline()?))?;
        let registration: Table = load_script(&lua, &entry).context("load Luau plugin")?;
        startup.check()?;
        drop(startup);

        let manifest = read_manifest(&root)?;
        let version = registration
            .raw_get::<Option<String>>("version")?
            .or_else(|| {
                manifest
                    .as_ref()
                    .map(|manifest| manifest.version.to_string())
            })
            .unwrap_or_else(|| "0.0.0".to_owned());
        let cache_version = registration
            .raw_get::<Option<String>>("cache_version")?
            .or_else(|| manifest.and_then(|manifest| manifest.cache_version));

        let mut roles = HashSet::new();
        for role in Role::ALL {
            let key = role.name();
            if let Some(table) = registration.raw_get::<Option<Table>>(key)? {
                let handlers = table.raw_get::<Option<Table>>(key)?.unwrap_or(table);
                registration.raw_set(key, handlers)?;
                roles.insert(key);
            }
        }
        Ok(Self(Arc::new(PluginInner {
            config,
            vm: Mutex::new(Vm { registration, lua }),
            version,
            cache_version,
            roles,
        })))
    }

    pub fn has_role(&self, role: Role) -> bool {
        self.0.roles.contains(role.name())
    }

    fn lock_vm(&self, ctx: &PluginContext, deadline: Instant) -> Result<MutexGuard<'_, Vm>> {
        loop {
            ctx.cancel_token().check()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "Luau call timed out waiting for the VM"
            );
            match self.0.vm.try_lock() {
                Ok(vm) => return Ok(vm),
                Err(TryLockError::WouldBlock) => {
                    thread::sleep(Duration::from_millis(5).min(remaining))
                }
                Err(error @ TryLockError::Poisoned(_)) => anyhow::bail!("{error}"),
            }
        }
    }

    fn basic_call<T>(&self, ctx: &PluginContext, call: impl FnOnce(&Vm) -> Result<T>) -> Result<T> {
        let deadline = self.0.config.deadline()?;
        let vm = self.lock_vm(ctx, deadline)?;
        let scope = ActiveCall::new(&vm.lua, CallScope::request(ctx, deadline))?;
        let result = call(&vm);
        scope.check()?;
        result
    }

    fn typed_call<T: DeserializeOwned>(
        &self,
        ctx: &PluginContext,
        role: Role,
        method: &str,
        params: impl Serialize,
    ) -> Result<T> {
        self.basic_call(ctx, |vm| {
            let output = vm.required(role, method)?.call(vm.lua.to_value(&params)?)?;
            Ok(vm.lua.from_value(output)?)
        })
    }
}

impl Vm {
    fn handler(&self, role: Role, method: &str) -> mlua::Result<Value> {
        self.registration
            .raw_get::<Table>(role.name())?
            .raw_get(method)
    }

    fn required(&self, role: Role, method: &str) -> Result<Function> {
        match self.handler(role, method)? {
            Value::Function(function) => Ok(function),
            Value::Nil => unsupported(&format!("{}.{method}", role.name())),
            _ => anyhow::bail!("{}.{} must be a function", role.name(), method),
        }
    }
}

fn read_manifest(root: &Path) -> Result<Option<PluginManifest>> {
    let name = Path::new("spatial-plugin.toml");
    match std::fs::symlink_metadata(root.join(name)) {
        Ok(_) => {
            let path = script_path(root, name)?;
            Ok(Some(PluginManifest::parse_toml(&read_script(&path)?)?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl PluginLifecycle for Plugin {
    fn plugin_version(&self) -> &str {
        &self.0.version
    }

    fn capabilities(&self) -> Vec<String> {
        Role::ALL
            .into_iter()
            .filter(|&role| self.has_role(role))
            .map(|role| role.name().to_owned())
            .collect()
    }

    fn cache_version(&self) -> Option<&str> {
        self.0.cache_version.as_deref()
    }

    fn configure(&self, ctx: &PluginContext, params: PluginConfigureParams) -> Result<()> {
        self.basic_call(ctx, |vm| {
            if let Some(function) = vm.registration.raw_get::<Option<Function>>("configure")? {
                function.call::<()>(vm.lua.to_value(&params)?)?;
            }
            Ok(())
        })
    }

    fn health(&self, ctx: &PluginContext) -> Result<PluginHealthResult> {
        self.basic_call(ctx, |vm| {
            let function = vm.registration.raw_get::<Option<Function>>("health")?;
            match function
                .map(|function| function.call::<Value>(()))
                .transpose()?
            {
                None => Ok(PluginHealthResult {
                    ok: true,
                    message: None,
                }),
                Some(Value::Boolean(ok)) => Ok(PluginHealthResult { ok, message: None }),
                Some(value) => Ok(vm.lua.from_value(value)?),
            }
        })
    }

    fn shutdown(&self, ctx: &PluginContext) -> Result<()> {
        self.basic_call(ctx, |vm| {
            if let Some(function) = vm.registration.raw_get::<Option<Function>>("shutdown")? {
                function.call::<()>(())?;
            }
            Ok(())
        })
    }
}

impl SourceHandler for Plugin {
    fn schema(&self, ctx: &PluginContext) -> Result<SourceSchema> {
        self.basic_call(ctx, |vm| {
            let table = match vm.handler(Role::Source, "schema")? {
                Value::Function(function) => function.call::<Table>(())?,
                Value::Table(table) => table,
                Value::Nil => return unsupported("source.schema"),
                _ => anyhow::bail!("source.schema must be a table or function"),
            };
            let schema = vm.lua.create_table()?;
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                schema.raw_set(key, value)?;
            }
            schema.raw_set("plugin_id", ctx.plugin_id())?;
            schema.raw_set("alias", ctx.alias())?;
            if schema.raw_get::<Value>("label")?.is_nil() {
                schema.raw_set("label", ctx.alias())?;
            }
            Ok(vm.lua.from_value(Value::Table(schema))?)
        })
    }

    fn validate(
        &self,
        ctx: &PluginContext,
        params: SourceValidateParams,
    ) -> Result<SourceValidateResult> {
        self.basic_call(ctx, |vm| match vm.handler(Role::Source, "validate")? {
            Value::Function(function) => Ok(vm
                .lua
                .from_value(function.call(vm.lua.to_value(&params)?)?)?),
            Value::Nil => Ok(SourceValidateResult {
                valid: true,
                normalized: Some(params.config),
                error: None,
            }),
            _ => anyhow::bail!("source.validate must be a function"),
        })
    }

    fn ingest(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: SourceIngestParams,
    ) -> Result<()> {
        let deadline = self.0.config.deadline()?;
        let mut source = SourceEmission {
            ingest_id: params.ingest_id,
            next_seq: Arc::default(),
            entry: None,
        };
        let entry_count = params.entries.len();
        if entry_count == 0 {
            return source.emit(ctx, deadline, Default::default(), true);
        }
        for (index, entry) in params.entries.into_iter().enumerate() {
            let vm = self.lock_vm(ctx, deadline)?;
            let entry = Arc::new(entry);
            source.entry = Some(Arc::clone(&entry));
            let mut scope = CallScope::request(ctx, deadline);
            scope.source = Some(source.clone());
            let scope = ActiveCall::new(&vm.lua, scope)?;
            let input = vm.lua.create_table()?;
            let entry = vm.lua.to_value(entry.as_ref())?;
            input.raw_set("ingest_id", id_value(&vm.lua, params.ingest_id)?)?;
            input.raw_set("credit_window", params.credit_window)?;
            input.raw_set("entries", vm.lua.create_sequence_from([entry.clone()])?)?;
            input.raw_set("entry", entry)?;
            let output = vm.required(Role::Source, "ingest")?.call(input)?;
            scope.check()?;
            let complete = index + 1 == entry_count;
            if !matches!(output, Value::Nil) || complete {
                let output = source_output(&vm.lua, output)?;
                drop(scope);
                drop(vm);
                source.emit(ctx, deadline, output, complete)?;
            }
        }
        Ok(())
    }

    fn resolve_stream(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: MediaResolveStreamParams,
    ) -> Result<MediaResolveStreamResult> {
        self.typed_call(ctx, Role::Source, "resolve_stream", params)
    }

    fn download(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: MediaDownloadParams,
    ) -> Result<MediaDownloadResult> {
        self.typed_call(ctx, Role::Source, "download", params)
    }

    fn fetch(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: MediaFetchParams,
    ) -> Result<MediaFetchResult> {
        self.typed_call(ctx, Role::Source, "fetch", params)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ItemOutput {
    attributes: BTreeMap<String, FacetValue>,
    scores: BTreeMap<String, f32>,
    representations: Vec<Representation>,
}

struct OutputIdentity {
    batch: Arc<()>,
    index: usize,
}

impl UserData for OutputIdentity {}

fn item_table(lua: &Lua, item: &EnrichBatchItem, batch: Arc<()>, index: usize) -> Result<Table> {
    let Value::Table(table) = lua.to_value(item)? else {
        anyhow::bail!("batch item did not encode as a table");
    };
    table.raw_set("item_id", id_value(lua, item.item_id)?)?;
    table.raw_set("repr_index", 0)?;
    let identity = lua.create_userdata(OutputIdentity { batch, index })?;
    table.raw_set(
        "result",
        lua.create_function(move |lua, (_, fields): (Table, Table)| {
            let result = lua.create_table_with_capacity(2, 0)?;
            result.raw_set(1, identity.clone())?;
            result.raw_set(2, fields)?;
            result.set_readonly(true);
            Ok(result)
        })?,
    )?;
    Ok(table)
}

fn output_fields(lua: &Lua, item: &EnrichBatchItem, fields: Table) -> Result<EnrichItemOutput> {
    let values: ItemOutput = lua.from_value(Value::Table(fields.clone()))?;
    let state = match fields.raw_get::<Value>("state")? {
        Value::Nil => None,
        Value::String(state) => Some(match state.to_str()?.as_ref() {
            "done" => EnricherItemState::Done,
            "pending" => EnricherItemState::Pending,
            "n/a" => EnricherItemState::NotApplicable {
                reason: fields.raw_get("reason")?,
            },
            "failed" => EnricherItemState::Failed {
                reason: fields.raw_get("reason")?,
            },
            _ => anyhow::bail!("invalid enrich item state"),
        }),
        state => Some(lua.from_value(state)?),
    };
    let mut output = item_result(item);
    output.attributes = values.attributes;
    output.scores = values.scores;
    output.representations = values.representations;
    output.state = state;
    Ok(output)
}

impl EnricherHandler for Plugin {
    fn enrich(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: EnrichBatchParams,
    ) -> Result<EnrichBatchResult> {
        let deadline = self.0.config.deadline()?;
        let vm = self.lock_vm(ctx, deadline)?;
        let mut grants = HashMap::new();
        for item in &params.items {
            ensure!(
                grants.insert(item.item_id, item.repr.clone()).is_none(),
                "duplicate item ID in enrich batch"
            );
        }
        let mut call = CallScope::request(ctx, deadline);
        call.grants = Arc::new(grants);
        let scope = ActiveCall::new(&vm.lua, call)?;
        let batch = vm.lua.create_table()?;
        batch.raw_set("enricher_id", params.enricher_id)?;
        batch.raw_set("request_id", id_value(&vm.lua, params.request_id)?)?;
        batch.raw_set("control_values", vm.lua.to_value(&params.control_values)?)?;
        let items = vm.lua.create_table_with_capacity(params.items.len(), 0)?;
        let identity = Arc::new(());
        for (index, item) in params.items.iter().enumerate() {
            items.raw_set(
                index + 1,
                item_table(&vm.lua, item, Arc::clone(&identity), index)?,
            )?;
        }
        batch.raw_set("items", items)?;
        let returned: Table = vm.required(Role::Enricher, "enrich")?.call(batch)?;
        // The callback grant ends with enrich(), before processing the returned values.
        scope.check()?;
        drop(scope);

        let mut result = EnrichBatchResult::default();
        let results = if let Some(results) = returned.raw_get::<Option<Table>>("results")? {
            result.sections = optional_field(&vm.lua, &returned, "sections")?;
            result.facet_schemas = optional_field(&vm.lua, &returned, "facet_schemas")?;
            results
        } else {
            returned
        };
        let mut seen = HashSet::new();
        for result_table in results.sequence_values::<Table>() {
            let result_table = result_table?;
            let output_identity = result_table.raw_get::<AnyUserData>(1)?;
            let output_identity = output_identity.borrow::<OutputIdentity>()?;
            let index = output_identity.index;
            ensure!(
                Arc::ptr_eq(&identity, &output_identity.batch) && seen.insert(index),
                "enrich result does not match an unused item in this batch"
            );
            let fields = result_table.raw_get::<Table>(2)?;
            result
                .results
                .push(output_fields(&vm.lua, &params.items[index], fields)?);
        }
        Ok(result)
    }
}

fn optional_field<T: DeserializeOwned + Default>(
    lua: &Lua,
    table: &Table,
    key: &str,
) -> mlua::Result<T> {
    let value: Value = table.raw_get(key)?;
    if value.is_nil() {
        return Ok(T::default());
    }
    lua.from_value(value)
}

impl LayoutHandler for Plugin {
    fn project(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: LayoutProjectParams,
        attachments: AttachmentMap,
    ) -> Result<LayoutProjectResult> {
        self.basic_call(ctx, |vm| {
            let Value::Table(input) = vm.lua.to_value(&params)? else {
                anyhow::bail!("layout input did not encode as a table");
            };
            let ids = params
                .item_ids
                .iter()
                .map(|&id| id_value(&vm.lua, id))
                .collect::<mlua::Result<Vec<_>>>()?;
            input.raw_set("item_ids", vm.lua.create_sequence_from(ids)?)?;
            let facets = vm.lua.create_table()?;
            for column in &params.facet_columns {
                let values = vm.lua.create_table()?;
                let key = match column {
                    FacetColumn::NumericF32 { key, .. } => {
                        for (index, value) in attachments.numeric(column)?.into_iter().enumerate() {
                            values.raw_set(index + 1, value)?;
                        }
                        key
                    }
                    FacetColumn::NumericF64 { key, .. } => {
                        for (index, value) in
                            attachments.numeric_f64(column)?.into_iter().enumerate()
                        {
                            values.raw_set(index + 1, value)?;
                        }
                        key
                    }
                    FacetColumn::Categorical { key, .. }
                    | FacetColumn::CategoricalInline { key, .. } => {
                        for (index, value) in
                            attachments.categorical(column)?.into_iter().enumerate()
                        {
                            values.raw_set(index + 1, value)?;
                        }
                        key
                    }
                };
                facets.raw_set(key.as_str(), values)?;
            }
            input.raw_set("facets", facets)?;
            let result = vm.required(Role::Layout, "project")?.call(input)?;
            Ok(vm.lua.from_value(result)?)
        })
    }
}

impl ActionHandler for Plugin {
    fn list(&self, ctx: &PluginContext) -> Result<ActionListResult> {
        self.basic_call(ctx, |vm| {
            let output = match vm.handler(Role::Action, "list")? {
                Value::Function(function) => function.call(())?,
                Value::Nil => return unsupported("action.list"),
                value => value,
            };
            Ok(vm.lua.from_value(output)?)
        })
    }

    fn state(&self, ctx: &PluginContext, params: ActionStateParams) -> Result<ActionListResult> {
        self.basic_call(ctx, |vm| match vm.handler(Role::Action, "state")? {
            Value::Function(function) => Ok(vm
                .lua
                .from_value(function.call(vm.lua.to_value(&params)?)?)?),
            Value::Nil => Ok(ActionListResult::default()),
            _ => anyhow::bail!("action.state must be a function"),
        })
    }

    fn execute(
        &self,
        ctx: &PluginContext,
        _cancel: &CancelToken,
        params: ActionExecuteParams,
    ) -> Result<ActionExecuteResult> {
        self.typed_call(ctx, Role::Action, "execute", params)
    }

    fn cancel(&self, ctx: &PluginContext, params: ActionCancelParams) -> Result<()> {
        self.basic_call(ctx, |vm| match vm.handler(Role::Action, "cancel")? {
            Value::Function(function) => {
                function.call(vm.lua.to_value(&params)?).map_err(Into::into)
            }
            Value::Nil => Ok(()),
            _ => anyhow::bail!("action.cancel must be a function"),
        })
    }
}
