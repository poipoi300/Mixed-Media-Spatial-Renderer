//! Shared test harness for running a `spatial_host` (in-process or as a
//! subprocess), calling its HTTP API, waiting on NDJSON catalog streams, and
//! tearing it down cleanly.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex, OnceLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use spatial_api::{
    CatalogStreamEvent, HealthResponse, PluginStatus, PluginSummary, ProjectionRequest,
    SpatialApiClient, AUTH_TOKEN_HEADER,
};
use tiny_http::{Request, Server};

use crate::{recv_within, wait_until_or_report, HANG_LIMIT};

/// Default authentication token used by test host instances.
pub const DEFAULT_TOKEN: &str = "fixture-host-token";

/// Kills and reaps a spawned child process on drop so failed tests never leak
/// orphan host processes.
pub struct ChildGuard(pub Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Ensures a workspace helper binary (such as `spatial-plugin-dimensions` or
/// `spatial-plugin-catalog-inspector`) exists next to `anchor_bin`, building it
/// at most once per test process when absent.
pub fn ensure_workspace_bin(anchor_bin: &Path, package: &str, bin_name: &str) -> PathBuf {
    static BUILT: OnceLock<Mutex<BTreeMap<String, PathBuf>>> = OnceLock::new();
    let cache = BUILT.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = cache.lock().unwrap();
    if let Some(path) = guard.get(bin_name) {
        return path.clone();
    }
    let profile_dir = anchor_bin
        .parent()
        .expect("anchor binary must have a parent profile directory");
    let filename = format!("{bin_name}{}", std::env::consts::EXE_SUFFIX);
    let binary = profile_dir.join(&filename);
    if !binary.is_file() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(workspace_root)
            .args(["build", "--locked", "-p", package, "--bin", bin_name])
            .arg("--target-dir")
            .arg(profile_dir.parent().unwrap());
        match profile_dir.file_name().and_then(|name| name.to_str()) {
            Some("debug") | None => {}
            Some(profile) => {
                cargo.args(["--profile", profile]);
            }
        }
        let status = cargo.status().expect("run cargo build for helper binary");
        assert!(status.success(), "failed to build helper binary {bin_name}");
        assert!(
            binary.is_file(),
            "helper binary missing after build: {}",
            binary.display()
        );
    }
    guard.insert(bin_name.to_owned(), binary.clone());
    binary
}

enum Backend {
    InProcess {
        server: Arc<Server>,
        done: Arc<AtomicBool>,
        thread: Option<JoinHandle<Vec<JoinHandle<()>>>>,
        on_shutdown: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    },
    Subprocess {
        child: ChildGuard,
    },
}

/// Running test host reachable over loopback HTTP.
pub struct HostHarness {
    pub url: String,
    pub token: String,
    pub client: Client,
    pub api: SpatialApiClient,
    backend: Backend,
}

impl HostHarness {
    /// Serves an `Arc`-shared host instance on an ephemeral loopback port,
    /// calling `on_shutdown(&host)` before stopping the listener on drop.
    pub fn serve_arc<H: Send + Sync + 'static>(
        token: impl Into<String>,
        host: Arc<H>,
        on_shutdown: impl FnOnce(&H) + Send + 'static,
        handle: impl Fn(&H, Request, SocketAddr) + Send + Sync + 'static,
    ) -> Self {
        let stop_host = Arc::clone(&host);
        Self::in_process(
            token,
            move || on_shutdown(&stop_host),
            move |request, address| handle(&host, request, address),
        )
    }

    /// Serves an in-process HTTP request handler on an ephemeral loopback port
    /// and stops it cleanly on drop.
    pub fn in_process(
        token: impl Into<String>,
        on_shutdown: impl FnOnce() + Send + 'static,
        handler: impl Fn(Request, SocketAddr) + Send + Sync + 'static,
    ) -> Self {
        let token = token.into();
        let server = Arc::new(Server::http("127.0.0.1:0").expect("bind loopback host server"));
        let address = server
            .server_addr()
            .to_ip()
            .expect("loopback server TCP address");
        let done = Arc::new(AtomicBool::new(false));
        let listening = Arc::clone(&server);
        let stop = Arc::clone(&done);
        let handler = Arc::new(handler);
        let thread = thread::spawn(move || {
            let mut handlers: Vec<JoinHandle<()>> = Vec::new();
            for request in listening.incoming_requests() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                handlers.retain(|handle| !handle.is_finished());
                let handler = Arc::clone(&handler);
                handlers.push(thread::spawn(move || handler(request, address)));
            }
            handlers
        });
        let url = format!("http://{address}");
        Self {
            client: build_client(),
            api: SpatialApiClient::new(&url).with_token(&token),
            url,
            token,
            backend: Backend::InProcess {
                server,
                done,
                thread: Some(thread),
                on_shutdown: Mutex::new(Some(Box::new(on_shutdown))),
            },
        }
    }

    /// Spawns a `spatial_host` subprocess on an ephemeral loopback port and
    /// waits until it announces its listening URL.
    pub fn spawn_binary(
        host_bin: &Path,
        state_dir: &Path,
        plugins_dir: Option<&Path>,
        token: impl Into<String>,
        extra_args: &[&str],
    ) -> Self {
        let token = token.into();
        let mut command = Command::new(host_bin);
        command
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--token",
                &token,
                "--state-dir",
            ])
            .arg(state_dir);
        if let Some(plugins_dir) = plugins_dir {
            command.arg("--plugins-dir").arg(plugins_dir);
        }
        command.args(extra_args);
        Self::spawn_command(command, token)
    }

    /// Spawns an already-configured `spatial_host` [`Command`], waits for the
    /// `"Spatial host listening on "` banner on stderr within [`HANG_LIMIT`],
    /// and drains remaining stderr so the child never blocks on pipe buffers.
    pub fn spawn_command(command: Command, token: impl Into<String>) -> Self {
        let token = token.into();
        Self::spawn_command_inner(command, move || token)
    }

    /// Like [`Self::spawn_command`], reading the authentication token from
    /// `token_file` after the listening banner is printed (for `--write-token-file`).
    pub fn spawn_command_with_token_file(command: Command, token_file: &Path) -> Self {
        let path = token_file.to_path_buf();
        Self::spawn_command_inner(command, move || {
            std::fs::read_to_string(&path)
                .expect("read written host token file")
                .trim()
                .to_owned()
        })
    }

    fn spawn_command_inner(mut command: Command, load_token: impl FnOnce() -> String) -> Self {
        command.stderr(Stdio::piped());
        let mut child = ChildGuard(command.spawn().expect("spawn spatial_host"));
        let stderr = child.0.stderr.take().expect("piped spatial_host stderr");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Some(url) = line.trim().strip_prefix("Spatial host listening on ") {
                    let _ = tx.send(Ok(url.to_owned()));
                    let _ = io::copy(&mut reader, &mut io::sink());
                    return;
                }
                line.clear();
            }
            let _ = tx.send(Err("spatial_host exited before printing listening banner"));
        });
        let url = recv_within(&rx, "spatial_host listening banner")
            .expect("spatial_host should print listening banner");
        let token = load_token();
        Self {
            client: build_client(),
            api: SpatialApiClient::new(&url).with_token(&token),
            url,
            token,
            backend: Backend::Subprocess { child },
        }
    }

    /// Returns a mutable reference to the underlying subprocess, when started
    /// via [`Self::spawn_binary`] or [`Self::spawn_command`].
    pub fn child_mut(&mut self) -> Option<&mut Child> {
        match &mut self.backend {
            Backend::Subprocess { child } => Some(&mut child.0),
            Backend::InProcess { .. } => None,
        }
    }

    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, format!("{}{path}", self.url))
    }

    pub fn authorized(&self, method: Method, path: &str) -> RequestBuilder {
        self.request(method, path)
            .header(AUTH_TOKEN_HEADER, &self.token)
    }

    pub fn get_json(&self, path: &str) -> Value {
        json_response(
            self.authorized(Method::GET, path)
                .send()
                .expect("GET request to host"),
            StatusCode::OK,
        )
    }

    pub fn post_json(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .authorized(Method::POST, path)
            .json(&body)
            .send()
            .expect("POST request to host");
        let status = response.status().as_u16();
        (status, response.json().unwrap_or(Value::Null))
    }

    pub fn wait_json(&self, path: &str, ready: impl Fn(&Value) -> bool) -> Value {
        wait_until_or_report(path, Duration::from_millis(25), || {
            let body = self.get_json(path);
            if ready(&body) {
                Ok(body)
            } else {
                Err(body.to_string())
            }
        })
    }

    pub fn wait_health(&self) -> HealthResponse {
        wait_until_or_report("/health", Duration::from_millis(25), || {
            self.api.health().map_err(|err| err.to_string())
        })
    }

    pub fn wait_plugin(&self, id: &str, pred: impl Fn(&PluginSummary) -> bool) -> PluginSummary {
        wait_until_or_report(id, Duration::from_millis(25), || {
            let list = self.api.list_plugins().map_err(|err| err.to_string())?;
            if let Some(plugin) = list.plugins.iter().find(|p| p.id == id && pred(p)) {
                return Ok(plugin.clone());
            }
            Err(format!(
                "{:?}",
                list.plugins
                    .iter()
                    .map(|p| (&p.id, &p.version, p.status, &p.status_message))
                    .collect::<Vec<_>>()
            ))
        })
    }

    pub fn wait_plugins_running(&self, ids: &[&str]) {
        wait_until_or_report("plugins running", Duration::from_millis(25), || {
            let list = self.api.list_plugins().map_err(|err| err.to_string())?;
            let all_running = ids.iter().all(|id| {
                list.plugins
                    .iter()
                    .any(|plugin| plugin.id == *id && plugin.status == PluginStatus::Running)
            });
            if all_running {
                return Ok(());
            }
            Err(format!(
                "expected {ids:?} running, got {:?}",
                list.plugins
                    .iter()
                    .map(|p| (&p.id, p.status, &p.status_message))
                    .collect::<Vec<_>>()
            ))
        });
    }

    /// Opens an authenticated `/catalog/stream` session whose `Drop` closes the
    /// TCP socket immediately instead of blocking for the next host heartbeat.
    pub fn open_stream(&self, request: &ProjectionRequest) -> StreamSession {
        StreamSession::open(&self.url, &self.token, request)
    }
}

impl Drop for HostHarness {
    fn drop(&mut self) {
        if let Backend::InProcess {
            server,
            done,
            thread,
            on_shutdown,
        } = &mut self.backend
        {
            done.store(true, Ordering::Release);
            server.unblock();
            let handlers = thread
                .take()
                .and_then(|handle| handle.join().ok())
                .unwrap_or_default();
            if let Some(shutdown) = on_shutdown.get_mut().ok().and_then(Option::take) {
                shutdown();
            }
            for handle in handlers {
                let _ = handle.join();
            }
        }
    }
}

fn build_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(HANG_LIMIT)
        .build()
        .expect("build blocking HTTP test client")
}

/// Parses a JSON response body after asserting its HTTP status.
pub fn json_response(response: Response, status: StatusCode) -> Value {
    let actual = response.status();
    let body = response.text().expect("read response text");
    assert_eq!(actual, status, "{body}");
    serde_json::from_str(&body).expect("parse response JSON")
}

/// Active NDJSON `/catalog/stream` reader with instant socket-shutdown drop.
pub struct StreamSession {
    rx: mpsc::Receiver<CatalogStreamEvent>,
    stop: Arc<AtomicBool>,
    shutdown_sock: TcpStream,
    thread: Option<JoinHandle<()>>,
}

impl StreamSession {
    pub fn open(url: &str, token: &str, request: &ProjectionRequest) -> Self {
        let host_port = url
            .strip_prefix("http://")
            .expect("host URL must start with http://");
        let mut stream = TcpStream::connect(host_port).expect("connect to /catalog/stream");
        stream
            .set_read_timeout(Some(HANG_LIMIT))
            .expect("set stream read timeout");
        let shutdown_sock = stream.try_clone().expect("clone stream socket");
        let body = serde_json::to_vec(request).expect("serialize ProjectionRequest");
        let header = format!(
            "POST /catalog/stream HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             {AUTH_TOKEN_HEADER}: {token}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(header.as_bytes())
            .and_then(|()| stream.write_all(&body))
            .and_then(|()| stream.flush())
            .expect("write /catalog/stream HTTP request");

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .expect("read /catalog/stream HTTP status line");
        assert!(
            status_line.contains(" 200 "),
            "expected HTTP 200 from /catalog/stream, got {status_line:?}"
        );
        let mut chunked = false;
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .expect("read /catalog/stream response header");
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("transfer-encoding")
                    && value.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            if chunked {
                let mut ndjson = BufReader::new(ChunkedReader::new(reader));
                pump_ndjson(&mut ndjson, &tx, &stop_bg);
            } else {
                pump_ndjson(&mut reader, &tx, &stop_bg);
            }
        });
        Self {
            rx,
            stop,
            shutdown_sock,
            thread: Some(thread),
        }
    }

    pub fn receiver(&self) -> &mpsc::Receiver<CatalogStreamEvent> {
        &self.rx
    }

    pub fn next_event(&self) -> CatalogStreamEvent {
        recv_within(&self.rx, "catalog stream event")
    }

    pub fn try_next_event(&self, timeout: Duration) -> Option<CatalogStreamEvent> {
        self.rx.recv_timeout(timeout).ok()
    }

    pub fn wait_event(
        &self,
        mut pred: impl FnMut(&CatalogStreamEvent) -> bool,
    ) -> CatalogStreamEvent {
        self.wait_event_within(HANG_LIMIT, &mut pred)
            .unwrap_or_else(|seen| {
                panic!(
                    "timed out after {HANG_LIMIT:?} waiting for stream event; seen {} events:\n{}",
                    seen.len(),
                    seen.join("\n")
                )
            })
    }

    pub fn wait_event_within(
        &self,
        timeout: Duration,
        mut pred: impl FnMut(&CatalogStreamEvent) -> bool,
    ) -> Result<CatalogStreamEvent, Vec<String>> {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(seen);
            }
            match self.rx.recv_timeout(remaining) {
                Ok(ev) => {
                    if pred(&ev) {
                        return Ok(ev);
                    }
                    seen.push(format!("{ev:?}"));
                }
                Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(seen);
                }
            }
        }
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.shutdown_sock.shutdown(Shutdown::Both);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn pump_ndjson(
    reader: &mut impl BufRead,
    tx: &mpsc::Sender<CatalogStreamEvent>,
    stop: &AtomicBool,
) {
    let mut line = String::new();
    while !stop.load(Ordering::Acquire) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(event) = serde_json::from_str::<CatalogStreamEvent>(trimmed) {
                    if tx.send(event).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

/// Decodes HTTP/1.1 `Transfer-Encoding: chunked` payloads into a plain [`Read`]
/// stream so [`BufReader::read_line`] handles lines split across chunks.
struct ChunkedReader<R> {
    inner: R,
    remaining: usize,
    done: bool,
}

impl<R: BufRead> ChunkedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            done: false,
        }
    }

    fn read_chunk_size(&mut self) -> io::Result<usize> {
        let mut line = String::new();
        let n = self.inner.read_line(&mut line)?;
        if n == 0 {
            return Ok(0);
        }
        let hex = line.trim().split(';').next().unwrap_or("");
        usize::from_str_radix(hex, 16)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    fn consume_crlf(&mut self) -> io::Result<()> {
        let mut line = String::new();
        self.inner.read_line(&mut line)?;
        Ok(())
    }
}

impl<R: BufRead> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let size = self.read_chunk_size()?;
            if size == 0 {
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let take = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..take])?;
        if n == 0 {
            self.done = true;
            return Ok(0);
        }
        self.remaining -= n;
        if self.remaining == 0 {
            self.consume_crlf()?;
        }
        Ok(n)
    }
}
