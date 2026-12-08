//! Cancellable media-index connections and v2 binary vector framing.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use spatial_plugin_protocol::PluginActivityNotice;
use spatial_sdk::{CancelToken, PluginContext};

use crate::store::{lock_cancellable, Space, Vector};
use crate::Config;

const MAX_REQUEST: usize = 16 * 1024 * 1024;
const MAX_HEADER: usize = 256 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(40);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const TEXT_CACHE_CAPACITY: usize = 32;
const GPU_IDLE_GRACE: Duration = Duration::from_millis(750);
const MIB: u64 = 1024 * 1024;
const DAEMON_GPU_HEADROOM_MIB: u64 = 2048;

#[derive(Clone)]
pub(crate) struct Scope<'a> {
    pub cancel: &'a CancelToken,
    pub superseded: Option<&'a CancelToken>,
}

impl Scope<'_> {
    pub fn check(&self) -> Result<()> {
        self.cancel.check()?;
        if let Some(token) = self.superseded {
            token.check()?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct GpuGate(Mutex<GpuBurst>);

#[derive(Default)]
struct GpuBurst {
    request: Option<u64>,
    running: usize,
    idle_at: Option<Instant>,
    release_scheduled: bool,
}

struct GpuWork {
    gate: Arc<GpuGate>,
    ctx: PluginContext,
}

impl GpuGate {
    fn begin(
        self: &Arc<Self>,
        scope: &Scope<'_>,
        ctx: &PluginContext,
        jobs: usize,
        timeout: Duration,
    ) -> Result<GpuWork> {
        scope.check()?;
        let request = {
            let mut burst = self.0.lock().unwrap();
            let request = match burst.request {
                Some(request) => request,
                None => {
                    let request = ctx.request_gpu_yield(PluginActivityNotice {
                        busy_local_gpu: true,
                        local_gpu_shared: true,
                        active_jobs: u32::try_from(jobs).unwrap_or(u32::MAX),
                        message: Some("Embedding media".into()),
                        ..PluginActivityNotice::default()
                    })?;
                    burst.request = Some(request);
                    request
                }
            };
            burst.running += 1;
            burst.idle_at = None;
            request
        };
        let work = GpuWork {
            gate: Arc::clone(self),
            ctx: ctx.clone(),
        };
        let deadline = Instant::now() + timeout;
        while ctx.last_yield_ack() < request {
            scope.check()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        scope.check()?;
        Ok(work)
    }
}

impl Drop for GpuWork {
    fn drop(&mut self) {
        let mut burst = self.gate.0.lock().unwrap();
        burst.running -= 1;
        if burst.running != 0 {
            return;
        }
        burst.idle_at = Some(Instant::now() + GPU_IDLE_GRACE);
        if burst.release_scheduled {
            return;
        }
        burst.release_scheduled = true;
        let gate = Arc::clone(&self.gate);
        let ctx = self.ctx.clone();
        thread::spawn(move || loop {
            let delay = {
                let mut burst = gate.0.lock().unwrap();
                let Some(idle_at) = burst.idle_at else {
                    burst.release_scheduled = false;
                    return;
                };
                let remaining = idle_at.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = ctx.send_activity(PluginActivityNotice::default());
                    *burst = GpuBurst::default();
                    return;
                }
                remaining
            };
            thread::sleep(delay);
        });
    }
}

#[derive(Default, Deserialize)]
struct GpuStatus {
    supports_gpu: bool,
    gpu_resident: bool,
    driver_vram_free_bytes: Option<u64>,
    peak_vram_mib: u64,
    active_leases: Vec<Value>,
}

impl GpuStatus {
    fn gpu_blocker(&self) -> Option<&'static str> {
        if !self.supports_gpu {
            return Some("media-index backend does not support GPU inference");
        }
        if !self.active_leases.is_empty() {
            return Some("media-index GPU is reserved by another client");
        }
        None
    }

    fn admits_auto(&self) -> bool {
        let model_mib = if self.gpu_resident {
            0
        } else {
            self.peak_vram_mib
        };
        self.gpu_blocker().is_none()
            && self.driver_vram_free_bytes.is_some_and(|free| {
                free >= model_mib
                    .saturating_add(DAEMON_GPU_HEADROOM_MIB)
                    .saturating_mul(MIB)
            })
    }
}

pub(crate) enum RootPending {
    Paused,
    Remaining(usize),
    Unknown,
}

pub(crate) struct Daemon {
    config: Config,
    pub gpu: Arc<GpuGate>,
    bulk: Mutex<Option<Connection>>,
    query: Mutex<QueryConnection>,
    startup: Mutex<Startup>,
}

#[derive(Default)]
struct QueryConnection {
    connection: Option<Connection>,
    cache: HashMap<String, Arc<Vector>>,
}

#[derive(Default)]
struct Startup {
    child: Option<Child>,
    message: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Unavailable(String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unavailable {}

impl Daemon {
    pub fn new(config: Config, gpu: Arc<GpuGate>) -> Self {
        Self {
            config,
            gpu,
            bulk: Mutex::default(),
            query: Mutex::default(),
            startup: Mutex::default(),
        }
    }

    pub fn health(&self) -> Option<String> {
        self.startup.lock().unwrap().message.clone()
    }

    pub fn probe(&self, scope: &Scope<'_>) -> Result<()> {
        self.with_bulk(scope, |_| Ok(()))
    }

    pub fn with_bulk<T>(
        &self,
        scope: &Scope<'_>,
        call: impl FnOnce(&mut Wire<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        let mut slot = lock_cancellable(&self.bulk, || scope.check())?;
        let mut connection = self.connection(&mut slot, scope)?;
        let result = call(&mut connection.wire(scope));
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|error| error.is::<RemoteError>())
        {
            *slot = Some(connection);
        }
        result
    }

    pub fn text(
        &self,
        ctx: &PluginContext,
        scope: &Scope<'_>,
        texts: &[String],
    ) -> Result<Vec<Arc<Vector>>> {
        let mut query = lock_cancellable(&self.query, || scope.check())?;
        let mut connection = self.connection(&mut query.connection, scope)?;
        if connection.fresh {
            query.cache.clear();
            connection.fresh = false;
        }
        let mut missing: Vec<String> = Vec::new();
        for text in texts {
            if !query.cache.contains_key(text) && !missing.contains(text) {
                missing.push(text.clone());
            }
        }
        let result = if missing.is_empty() {
            Ok(Vec::new())
        } else {
            self.inference(
                &mut connection.wire(scope),
                ctx,
                missing.len(),
                true,
                |wire, device| wire.embed_text(&missing, device),
            )
        };
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|error| error.is::<RemoteError>())
        {
            query.connection = Some(connection);
        }
        let new = result?;
        scope.check()?;
        let fresh: HashMap<_, _> = missing.into_iter().zip(new).collect();
        let output = texts
            .iter()
            .map(|text| Arc::clone(fresh.get(text).unwrap_or_else(|| &query.cache[text])))
            .collect();
        if query.cache.len() + fresh.len() > TEXT_CACHE_CAPACITY {
            query.cache.clear();
        }
        query.cache.extend(fresh);
        Ok(output)
    }

    pub fn inference<T>(
        &self,
        wire: &mut Wire<'_, '_>,
        ctx: &PluginContext,
        jobs: usize,
        may_infer: bool,
        call: impl Fn(&mut Wire<'_, '_>, &str) -> Result<T>,
    ) -> Result<T> {
        if !may_infer || self.config.device == "cpu" {
            return call(wire, "cpu");
        }
        let auto = self.config.device == "auto";
        let status = wire.gpu_status()?;
        if let Some(blocker) = status.as_ref().and_then(GpuStatus::gpu_blocker) {
            ensure!(auto, "{blocker}");
            return call(wire, "cpu");
        }
        let gpu = self
            .gpu
            .begin(wire.scope, ctx, jobs, self.config.yield_timeout)?;
        // Viewers may still hold their textures in the first VRAM sample.
        let status = if auto && status.as_ref().is_some_and(|status| !status.admits_auto()) {
            wire.gpu_status()?
        } else {
            status
        };
        let device = match (auto, status) {
            (true, None) => "auto",
            (true, Some(status)) if !status.admits_auto() => {
                drop(gpu);
                return call(wire, "cpu");
            }
            _ => "gpu",
        };
        let result = call(wire, device);
        if auto
            && result.as_ref().is_err_and(|error| {
                error.downcast_ref::<RemoteError>().is_some_and(|error| {
                    matches!(
                        error.code.as_str(),
                        "gpu_yield_blocked" | "insufficient_vram" | "gpu_unavailable"
                    )
                })
            })
        {
            drop(gpu);
            return call(wire, "cpu");
        }
        result
    }

    fn connection(&self, slot: &mut Option<Connection>, scope: &Scope<'_>) -> Result<Connection> {
        if let Some(connection) = slot.take() {
            return Ok(connection);
        }
        let Some(path) = &self.config.socket_path else {
            return Err(
                Unavailable("Set a media-index socket path or XDG_RUNTIME_DIR".into()).into(),
            );
        };
        let socket = match UnixStream::connect(path) {
            Ok(socket) => socket,
            Err(error) => {
                scope.check()?;
                let mut startup = self.startup.lock().unwrap();
                if !self.config.daemon_command.is_empty()
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    )
                {
                    if let Err(error) = startup.start(&self.config.daemon_command, path) {
                        startup.message = Some(format!("Could not start media-index: {error:#}"));
                    } else {
                        startup.message = Some("Waiting for media-index to start".into());
                    }
                } else {
                    startup.message = Some(format!(
                        "Waiting for media-index at {}: {error}",
                        path.display()
                    ));
                }
                return Err(Unavailable(startup.message.clone().unwrap()).into());
            }
        };
        let connection = Connection::negotiate(socket, scope)?;
        self.startup.lock().unwrap().message = None;
        Ok(connection)
    }
}

impl Startup {
    fn start(&mut self, command: &str, socket_path: &Path) -> Result<()> {
        if let Some(child) = &mut self.child {
            if child.try_wait()?.is_none() {
                return Ok(());
            }
        }
        self.child = Some(spawn_detached(&mut daemon_command(command, socket_path)?)?);
        Ok(())
    }
}

fn daemon_command(command: &str, socket_path: &Path) -> Result<Command> {
    let args = shlex::split(command).context("Invalid quoting in daemon command")?;
    let (program, args) = args.split_first().context("Daemon command is empty")?;
    let mut command = Command::new(program);
    let media_index = Path::new(program)
        .file_name()
        .is_some_and(|name| name == "media-index");
    if media_index && args.is_empty() {
        command.arg("--socket").arg(socket_path).arg("daemon");
    } else {
        if media_index && args.first().is_some_and(|arg| arg == "daemon") {
            command.arg("--socket").arg(socket_path);
        }
        command.args(args.iter().map(|arg| {
            if arg == "{socket}" {
                socket_path.as_os_str()
            } else {
                arg.as_ref()
            }
        }));
    }
    command.env("MEDIA_INDEX_SOCKET", socket_path);
    Ok(command)
}

fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // setsid is async-signal-safe and isolates the daemon from worker group termination.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

struct Connection {
    socket: BufReader<UnixStream>,
    spaces: Option<BTreeMap<String, AdvertisedSpace>>,
    fresh: bool,
}

#[derive(Deserialize)]
struct AdvertisedSpace {
    space_id: String,
    dimension: usize,
    dtype: String,
    #[serde(default)]
    shared_with: Vec<String>,
}

impl Connection {
    fn negotiate(socket: UnixStream, scope: &Scope<'_>) -> Result<Self> {
        socket.set_read_timeout(Some(POLL))?;
        socket.set_write_timeout(Some(POLL))?;
        let mut connection = Self {
            socket: BufReader::new(socket),
            spaces: None,
            fresh: true,
        };
        let mut wire = connection.wire(scope);
        let header = wire.request(json!({"cmd": "hello", "client": "spatial-renderer", "protocol_version": 2, "pool": "mean"}))?;
        match header.status() {
            Ok(2) => {
                #[derive(Deserialize)]
                struct Hello {
                    embedding_spaces: BTreeMap<String, AdvertisedSpace>,
                }
                let hello: Hello = header.decode()?;
                for (modality, space) in &hello.embedding_spaces {
                    ensure!(
                        space.dtype == "float32"
                            && space.dimension > 0
                            && !space.space_id.is_empty(),
                        "Invalid media-index embedding space for {modality}"
                    );
                    for shared in &space.shared_with {
                        ensure!(hello.embedding_spaces.get(shared).is_some_and(|other|
                            other.space_id == space.space_id && other.dimension == space.dimension),
                            "media-index advertises incompatible shared space for {modality} and {shared}");
                    }
                }
                connection.spaces = Some(hello.embedding_spaces);
            }
            Err(error)
                if error
                    .downcast_ref::<RemoteError>()
                    .is_some_and(|error| error.code == "unknown_command") => {}
            Ok(version) => bail!("Unsupported media-index hello version {version}"),
            Err(error) => return Err(error),
        }
        Ok(connection)
    }

    fn wire<'a, 'b>(&'a mut self, scope: &'a Scope<'b>) -> Wire<'a, 'b> {
        Wire {
            connection: self,
            scope,
            deadline: Instant::now() + REQUEST_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy)]
enum VectorSource {
    Index,
    Paths,
}

pub(crate) struct Wire<'a, 'b> {
    connection: &'a mut Connection,
    scope: &'a Scope<'b>,
    deadline: Instant,
}

impl Wire<'_, '_> {
    fn check(&self) -> Result<()> {
        self.scope.check()?;
        ensure!(
            Instant::now() < self.deadline,
            "media-index request timed out"
        );
        Ok(())
    }

    fn request(&mut self, request: Value) -> Result<Header> {
        let mut bytes = serde_json::to_vec(&request)?;
        ensure!(
            bytes.len() < MAX_REQUEST,
            "media-index request exceeds 16 MiB"
        );
        bytes.push(b'\n');
        let mut pending = bytes.as_slice();
        while !pending.is_empty() {
            self.check()?;
            match self.connection.socket.get_mut().write(pending) {
                Ok(0) => bail!("media-index socket closed during write"),
                Ok(count) => pending = &pending[count..],
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error).context("write media-index request"),
            }
        }
        let mut line = Vec::new();
        loop {
            self.check()?;
            let available = match self.connection.socket.fill_buf() {
                Ok([]) => bail!("media-index closed before sending a response"),
                Ok(bytes) => bytes,
                Err(error) if retry(&error) => continue,
                Err(error) => return Err(error).context("read media-index response"),
            };
            let newline = available.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(available.len(), |index| index + 1);
            ensure!(
                line.len() + count <= MAX_HEADER + 1,
                "media-index response header exceeds 256 MiB"
            );
            line.extend_from_slice(&available[..count]);
            self.connection.socket.consume(count);
            if newline.is_some() {
                break;
            }
        }
        Ok(Header(line))
    }

    fn read_binary_exact(&mut self, mut bytes: &mut [u8]) -> Result<()> {
        while !bytes.is_empty() {
            self.check()?;
            match self.connection.socket.read(bytes) {
                Ok(0) => bail!("Truncated media-index binary payload"),
                Ok(count) => bytes = &mut bytes[count..],
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error).context("read media-index binary payload"),
            }
        }
        Ok(())
    }

    pub fn is_v2(&self) -> bool {
        self.connection.spaces.is_some()
    }

    pub fn indexed_roots(&mut self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Status {
            indexing: Indexing,
        }
        #[derive(Deserialize)]
        struct Indexing {
            #[serde(default)]
            roots: Vec<String>,
        }
        let header = self.request(json!({"cmd": "status"}))?;
        header.status()?;
        Ok(header.decode::<Status>()?.indexing.roots)
    }

    fn gpu_status(&mut self) -> Result<Option<GpuStatus>> {
        #[derive(Deserialize)]
        struct Status {
            gpu: Option<GpuStatus>,
        }
        let header = self.request(json!({"cmd": "status"}))?;
        match header.status() {
            Ok(_) => Ok(header.decode::<Status>()?.gpu),
            Err(error)
                if error
                    .downcast_ref::<RemoteError>()
                    .is_some_and(|error| error.code == "unknown_command") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn pending_files(&mut self, root: &str, estimate: bool) -> Result<RootPending> {
        let status = self.request(json!({"cmd": "status"}))?;
        let value: Value = status.decode()?;
        if value["indexing"]["state"] == "paused" {
            return Ok(RootPending::Paused);
        }
        if !estimate
            || !value["backend"]["default_layout_space_id"]
                .as_str()
                .is_some_and(|id| id.ends_with(":mean"))
        {
            return Ok(RootPending::Unknown);
        }
        #[derive(Deserialize)]
        struct Estimate {
            pending_files: usize,
        }
        let header = self.request(json!({"cmd": "estimate", "roots": [root]}))?;
        match header.status() {
            Ok(_) => Ok(RootPending::Remaining(
                header.decode::<Estimate>()?.pending_files,
            )),
            Err(error)
                if error
                    .downcast_ref::<RemoteError>()
                    .is_some_and(|error| error.code == "unknown_command") =>
            {
                Ok(RootPending::Unknown)
            }
            Err(error) => Err(error),
        }
    }

    pub fn index_folders(
        &mut self,
        root: &str,
        batch_size: usize,
        device: &str,
    ) -> Result<IndexStep> {
        let header = self.request(json!({
            "cmd": "index_folders", "roots": [root], "steps": 1, "batch_size": batch_size,
            "pool": "mean", "device": device
        }))?;
        header.status()?;
        header.decode()
    }

    pub fn vectors(&mut self, root: &str) -> Result<Rows> {
        let mut request = json!({"cmd": "vectors", "roots": [root], "pool": "mean"});
        if self.is_v2() {
            request["binary"] = json!(true);
        }
        let header = self.request(request)?;
        self.read_rows(header, VectorSource::Index)
    }

    pub fn embed_paths(
        &mut self,
        paths: &[String],
        known_digests: &BTreeMap<&str, &str>,
        device: &str,
    ) -> Result<Rows> {
        let request = if self.is_v2() {
            json!({"cmd": "embed_paths", "paths": paths, "persist": false, "binary": true,
                   "known_digests": known_digests, "pool": "mean", "device": device})
        } else {
            json!({"cmd": "embed_images", "paths": paths, "persist": false, "pool": "mean", "device": device})
        };
        let header = self.request(request)?;
        self.read_rows(header, VectorSource::Paths)
    }

    fn embed_text(&mut self, texts: &[String], device: &str) -> Result<Vec<Arc<Vector>>> {
        let header = self.request(
            json!({"cmd": "embed_text", "texts": texts, "pool": "mean", "device": device}),
        )?;
        header.status()?;
        let response: TextResponse = header.decode()?;
        ensure!(
            response.vectors.len() == texts.len(),
            "media-index returned the wrong number of text vectors"
        );
        let space = response.space(self.connection.spaces.as_ref())?;
        response
            .vectors
            .into_iter()
            .map(|values| Vector::normalized(space.clone(), values, None).map(Arc::new))
            .collect()
    }

    fn read_rows(&mut self, header: Header, source: VectorSource) -> Result<Rows> {
        match header.status()? {
            1 if !self.is_v2() => {
                let response: JsonRows = header.decode()?;
                let space = Space {
                    id: response.layout_space_id,
                    dim: response.dim,
                };
                let rows = response.vectors.into_iter().map(|(path, values)| {
                    let row = vector_row(space.clone(), values, None);
                    (path, row)
                });
                let errors = response
                    .errors
                    .into_iter()
                    .map(|(path, error)| (path, Row::Failed(error)));
                Ok(rows.chain(errors).collect())
            }
            2 if self.is_v2() => self.read_binary(header.decode()?, source),
            version => bail!("Unexpected media-index vector response version {version}"),
        }
    }

    fn read_binary(&mut self, header: BinaryHeader, source: VectorSource) -> Result<Rows> {
        let mut streams = HashMap::new();
        let mut offset = 0usize;
        for (index, stream) in header.binary_streams.iter().enumerate() {
            ensure!(
                stream.dim > 0
                    && stream.count > 0
                    && stream.dtype == "float32"
                    && stream.endianness == "little",
                "Invalid media-index float32 stream"
            );
            ensure!(
                stream
                    .dim
                    .checked_mul(stream.count)
                    .and_then(|width| width.checked_mul(4))
                    == Some(stream.byte_length)
                    && stream.byte_offset == offset,
                "Invalid media-index stream offsets or sizes"
            );
            ensure!(
                streams.insert(stream.stream_id.as_str(), index).is_none(),
                "Duplicate media-index stream ID"
            );
            offset = offset
                .checked_add(stream.byte_length)
                .context("Binary payload length overflow")?;
        }
        ensure!(
            offset == header.total_binary_bytes,
            "Invalid media-index binary payload size"
        );

        let mut entries: Vec<BTreeMap<usize, BinaryItem>> =
            (0..streams.len()).map(|_| BTreeMap::new()).collect();
        let mut rows = BTreeMap::new();
        for item in header.items {
            self.scope.check()?;
            if item.status == "ok" {
                let id = item
                    .stream_id
                    .as_deref()
                    .context("Missing media-index stream ID")?;
                let index = *streams.get(id).context("Unknown media-index stream ID")?;
                let stream = &header.binary_streams[index];
                let vector = item
                    .vector_offset
                    .context("Missing media-index vector offset")?;
                ensure!(
                    vector < stream.count
                        && item.dim == Some(stream.dim)
                        && item.modality.as_deref() == Some(stream.modality.as_str())
                        && item.space_id.as_deref() == Some(stream.space_id.as_str()),
                    "media-index vector does not match its stream"
                );
                ensure!(
                    entries[index].insert(vector, item).is_none(),
                    "Duplicate media-index vector offset"
                );
            } else {
                let reason = item
                    .error
                    .unwrap_or_else(|| format!("media-index: {}", item.status));
                let row = match item.status.as_str() {
                    "unchanged" => Row::Unchanged {
                        space: Space {
                            id: item.space_id.context("Missing unchanged embedding space")?,
                            dim: item.dim.context("Missing unchanged embedding dimension")?,
                        },
                        sha256: item.sha256,
                    },
                    "missing" | "unsupported" | "incompatible_space" => Row::NotApplicable(reason),
                    _ => Row::Failed(reason),
                };
                ensure!(
                    rows.insert(item.path, row).is_none(),
                    "Duplicate media-index item path"
                );
            }
        }

        for (stream, entries) in header.binary_streams.into_iter().zip(entries) {
            ensure!(
                entries.len() == stream.count,
                "media-index stream contains unreferenced vectors"
            );
            let matches_space = match (source, &header.layout_space_id) {
                (VectorSource::Index, Some(layout)) => {
                    layout == &stream.space_id && header.dim == Some(stream.dim)
                }
                _ => self
                    .connection
                    .spaces
                    .as_ref()
                    .and_then(|spaces| spaces.get(&stream.modality))
                    .is_some_and(|space| {
                        space.space_id == stream.space_id && space.dimension == stream.dim
                    }),
            };
            ensure!(
                matches_space,
                "media-index stream disagrees with its embedding space"
            );
            let space = Space {
                id: stream.space_id,
                dim: stream.dim,
            };
            // Decode one vector at a time and retain only the decoded rows.
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(space.dim * 4)?;
            bytes.resize(space.dim * 4, 0);
            for (_, item) in entries {
                self.read_binary_exact(&mut bytes)?;
                let row = vector_row(space.clone(), decode_f32(&bytes), item.sha256);
                ensure!(
                    rows.insert(item.path, row).is_none(),
                    "Duplicate media-index item path"
                );
            }
        }
        Ok(rows)
    }
}

fn decode_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

struct Header(Vec<u8>);

impl Header {
    fn status(&self) -> Result<u32> {
        #[derive(Deserialize)]
        struct Envelope {
            protocol_version: u32,
            ok: bool,
            error: Option<RemoteError>,
        }
        let envelope: Envelope = self.decode()?;
        ensure!(
            matches!(envelope.protocol_version, 1 | 2),
            "Unsupported media-index protocol version {}",
            envelope.protocol_version
        );
        if !envelope.ok {
            return Err(envelope
                .error
                .ok_or_else(|| anyhow!("media-index response has no error details"))?
                .into());
        }
        Ok(envelope.protocol_version)
    }

    fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.0).context("decode media-index response")
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RemoteError {
    pub code: String,
    message: String,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "media-index {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RemoteError {}

#[derive(Deserialize)]
pub(crate) struct IndexStep {
    pub state: String,
    #[serde(default)]
    pub indexed: usize,
    #[serde(default)]
    pub remaining: usize,
    #[serde(default)]
    pub errors: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct TextResponse {
    layout_space_id: Option<String>,
    space_id: Option<String>,
    dim: usize,
    vectors: Vec<Vec<f32>>,
}

impl TextResponse {
    fn space(&self, spaces: Option<&BTreeMap<String, AdvertisedSpace>>) -> Result<Space> {
        let id = self
            .space_id
            .as_ref()
            .or(self.layout_space_id.as_ref())
            .filter(|id| !id.is_empty())
            .context("Missing media-index text embedding space")?;
        if let Some(spaces) = spaces {
            let advertised = spaces
                .get("text")
                .context("media-index did not advertise a text embedding space")?;
            ensure!(
                self.dim == advertised.dimension && id == &advertised.space_id,
                "media-index text embedding space disagrees with hello"
            );
        }
        Ok(Space {
            id: id.clone(),
            dim: self.dim,
        })
    }
}

#[derive(Deserialize)]
struct JsonRows {
    layout_space_id: String,
    dim: usize,
    vectors: BTreeMap<String, Vec<f32>>,
    #[serde(default)]
    errors: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct BinaryHeader {
    layout_space_id: Option<String>,
    dim: Option<usize>,
    items: Vec<BinaryItem>,
    binary_streams: Vec<BinaryStream>,
    total_binary_bytes: usize,
}

#[derive(Deserialize)]
struct BinaryItem {
    path: String,
    #[serde(default = "ok_status")]
    status: String,
    modality: Option<String>,
    space_id: Option<String>,
    dim: Option<usize>,
    sha256: Option<String>,
    stream_id: Option<String>,
    vector_offset: Option<usize>,
    error: Option<String>,
}

fn ok_status() -> String {
    "ok".into()
}

#[derive(Deserialize)]
struct BinaryStream {
    stream_id: String,
    space_id: String,
    modality: String,
    dtype: String,
    endianness: String,
    dim: usize,
    count: usize,
    byte_offset: usize,
    byte_length: usize,
}

pub(crate) type Rows = BTreeMap<String, Row>;

pub(crate) enum Row {
    Ready(Arc<Vector>),
    Unchanged {
        space: Space,
        sha256: Option<String>,
    },
    NotApplicable(String),
    Failed(String),
}

fn vector_row(space: Space, values: Vec<f32>, sha256: Option<String>) -> Row {
    match Vector::normalized(space, values, sha256) {
        Ok(vector) => Row::Ready(Arc::new(vector)),
        Err(error) => Row::Failed(error.to_string()),
    }
}

impl Daemon {
    pub fn start_in_background(self: &Arc<Self>) -> Result<()> {
        let daemon = Arc::clone(self);
        thread::Builder::new()
            .name("media-index-startup".into())
            .spawn(move || {
                let cancel = CancelToken::default();
                let scope = Scope {
                    cancel: &cancel,
                    superseded: None,
                };
                if let Err(error) = daemon.probe(&scope) {
                    daemon.startup.lock().unwrap().message = Some(error.to_string());
                }
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_rows_keep_valid_vectors_alongside_explicit_nulls() {
        let (mut sender, socket) = UnixStream::pair().unwrap();
        sender.write_all(&1.0f32.to_le_bytes()).unwrap();
        let mut connection = Connection {
            socket: BufReader::new(socket),
            spaces: Some(BTreeMap::from([(
                "audio".to_owned(),
                AdvertisedSpace {
                    space_id: "custom-audio".into(),
                    dimension: 1,
                    dtype: "float32".into(),
                    shared_with: vec![],
                },
            )])),
            fresh: false,
        };
        let cancel = CancelToken::default();
        let scope = Scope {
            cancel: &cancel,
            superseded: None,
        };
        let mut wire = connection.wire(&scope);
        let header: BinaryHeader = serde_json::from_str(r#"{
            "items": [
                {"path":"/missing","status":"missing","modality":null,"space_id":null,"dim":null,
                 "stream_id":null,"vector_offset":null,"sha256":null,"error":"File missing"},
                {"path":"/unsupported","status":"unsupported","modality":null,"space_id":null,"dim":null,
                 "stream_id":null,"vector_offset":null,"sha256":null,"error":null},
                {"path":"/sound.wav","status":"ok","modality":"audio","space_id":"custom-audio","dim":1,
                 "stream_id":"s0","vector_offset":0,"sha256":null,"error":null}
            ],
            "binary_streams":[{"stream_id":"s0","modality":"audio","space_id":"custom-audio","dim":1,
                "dtype":"float32","endianness":"little","count":1,"byte_offset":0,"byte_length":4}],
            "total_binary_bytes":4
        }"#).unwrap();
        let rows = wire.read_binary(header, VectorSource::Paths).unwrap();
        assert!(
            matches!(&rows["/missing"], Row::NotApplicable(message) if message == "File missing")
        );
        assert!(matches!(&rows["/unsupported"], Row::NotApplicable(_)));
        assert!(
            matches!(&rows["/sound.wav"], Row::Ready(vector) if vector.space.id == "custom-audio")
        );

        sender.write_all(&1.0f32.to_le_bytes()).unwrap();
        sender.write_all(&1.0f32.to_le_bytes()).unwrap();
        let indexed = json!({
            "layout_space_id": "legacy", "dim": 1,
            "items": [
                {"path":"/code.rs","modality":"code","space_id":"legacy","dim":1,"stream_id":"code","vector_offset":0},
                {"path":"/sound.wav","modality":"audio","space_id":"legacy","dim":1,"stream_id":"audio","vector_offset":0}
            ],
            "binary_streams": ([("code", 0), ("audio", 4)].map(|(modality, offset)| json!({
                "stream_id": modality, "modality":modality,"space_id":"legacy","dim":1,
                "dtype":"float32","endianness":"little","count":1,"byte_offset":offset,"byte_length":4
            }))),
            "total_binary_bytes": 8
        });
        let rows = wire
            .read_binary(
                serde_json::from_value(indexed).unwrap(),
                VectorSource::Index,
            )
            .unwrap();
        assert!(matches!(&rows["/code.rs"], Row::Ready(vector) if vector.space.id == "legacy"));
        assert!(matches!(&rows["/sound.wav"], Row::Ready(vector) if vector.space.id == "legacy"));
    }

    #[test]
    fn text_space_matches_authoritative_id_as_well_as_dimension() {
        let spaces = BTreeMap::from([(
            "text".into(),
            AdvertisedSpace {
                space_id: "custom-text".into(),
                dimension: 2,
                dtype: "float32".into(),
                shared_with: vec![],
            },
        )]);
        let legacy: TextResponse = serde_json::from_value(json!({
            "layout_space_id": "legacy", "dim": 2, "vectors": [[1.0, 0.0]]
        }))
        .unwrap();
        assert_eq!(legacy.space(None).unwrap().id, "legacy");
        assert!(legacy.space(Some(&spaces)).is_err());
        let advertised: TextResponse = serde_json::from_value(json!({
            "space_id": "custom-text", "layout_space_id": "legacy", "dim": 2, "vectors": [[1.0, 0.0]]
        })).unwrap();
        assert_eq!(advertised.space(Some(&spaces)).unwrap().id, "custom-text");
    }

    #[test]
    fn float32_wire_bits_are_preserved() {
        let bits = [
            0x8000_0000u32,
            0x3e12_3456,
            0x0000_0001,
            0x7fc0_0001,
            0xff80_0000,
        ];
        let bytes: Vec<_> = bits.into_iter().flat_map(u32::to_le_bytes).collect();
        assert_eq!(
            decode_f32(&bytes)
                .into_iter()
                .map(f32::to_bits)
                .collect::<Vec<_>>(),
            bits
        );
    }

    #[test]
    fn passes_the_socket_to_a_daemon_without_shell_interpolation() {
        let socket = Path::new("/run/user/test socket");
        let standard = daemon_command("media-index daemon --backend example", socket).unwrap();
        let args: Vec<_> = standard.get_args().collect();
        assert_eq!(
            args,
            [
                "--socket",
                "/run/user/test socket",
                "daemon",
                "--backend",
                "example"
            ]
        );
        let custom = daemon_command("'my launcher' '{socket}' '$VALUE'", socket).unwrap();
        assert_eq!(custom.get_program(), "my launcher");
        assert_eq!(
            custom.get_args().collect::<Vec<_>>(),
            ["/run/user/test socket", "$VALUE"]
        );
    }

    #[test]
    fn daemon_gets_a_separate_process_group_and_session() {
        let mut child = spawn_detached(Command::new("sleep").arg("30")).unwrap();
        let pid = child.id() as libc::pid_t;
        // Keep cleanup independent of the assertions.
        let (pgid, sid, current_pgid, current_sid) = unsafe {
            (
                libc::getpgid(pid),
                libc::getsid(pid),
                libc::getpgrp(),
                libc::getsid(0),
            )
        };
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((pgid, sid), (pid, pid));
        assert_ne!(pgid, current_pgid);
        assert_ne!(sid, current_sid);
    }
}
